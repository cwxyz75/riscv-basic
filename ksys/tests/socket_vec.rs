//! IPK3 on the host, through the syscall layer: `socket_writev` and `socket_readv` (the record, the vector, the order of the errors, the equality with the plain
//! calls), PEEK on a socket and on a channel, and the SOCKET topic of `object_get_info`. The fake machine's user memory is one window of 64 KiB at `BASE`.
use abi::limits::{PIPE_BUF, SOCKET_IO_MAX};
use abi::rights::Rights;
use abi::status::Status;
use abi::syscall as nr;

mod common;
use common::*;

const REC: u64 = BASE + 0x4F00;
/// The vector goes just after the record, unless it is long: then it has the place at `BASE + 0x8000`.
const IOV: u64 = BASE + 0x4F40;
const LONG_IOV: u64 = BASE + 0x8000;

/// The record at `REC` and the vector at `IOV`, and the call's arguments.
fn vec_args(w: &mut World, h: u64, flags: u64, iov: &[(u64, u64)]) -> [u64; 6] {
    let iov_at = if iov.len() > 32 { LONG_IOV } else { IOV };
    let mut r = Vec::new();
    for x in [1u64, iov_at, iov.len() as u64, flags] {
        r.extend_from_slice(&x.to_le_bytes());
    }
    w.poke(REC, &r);
    let mut v = Vec::new();
    for &(p, l) in iov {
        v.extend_from_slice(&p.to_le_bytes());
        v.extend_from_slice(&l.to_le_bytes());
    }
    if !v.is_empty() {
        w.poke(iov_at, &v);
    }
    [h, REC, 32, 0, 0, 0]
}

fn socket_info(w: &mut World, h: u64) -> abi::info::SocketInfo {
    abi::info::SocketInfo::from_bytes(&w.info(h, abi::info::SOCKET).unwrap())
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[test]
fn a_vector_of_1025_segments_is_refused_before_anything_moves() {
    for defer in [false, true] {
        let mut w = world();
        w.defer_reads = defer;
        let (x, y) = w.pair(nr::SOCKET_CREATE);
        w.poke(BASE, b"queued");
        w.ok(nr::SOCKET_WRITE, [x, BASE, 6, 0, 0, 0]);
        let many: Vec<(u64, u64)> = (0..1025).map(|i| (BASE + 0x1000 + i, 1)).collect();
        let a = vec_args(&mut w, x, 0, &many);
        assert_eq!(w.err(nr::SOCKET_WRITEV, a), Status::InvalidArgs);
        let a = vec_args(&mut w, y, 0, &many);
        assert_eq!(w.err(nr::SOCKET_READV, a), Status::InvalidArgs);
        let i = socket_info(&mut w, y);
        assert_eq!((i.written, i.read, i.queued), (6, 0, 6), "nothing moved");
        // 1024 are fine
        let a = vec_args(&mut w, y, 0, &many[..1024]);
        assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(6));
        assert_eq!(w.peek(BASE + 0x1000, 6), b"queued");
        let a = vec_args(&mut w, x, 0, &many[..1024]);
        assert_eq!(w.ok(nr::SOCKET_WRITEV, a).0, Some(1024));
    }
}

#[test]
fn vectored_calls_move_what_the_plain_calls_move() {
    for defer in [false, true] {
        for len in [0usize, 1, 100, 1023, 1024, 5000, 20000, 60000] {
            let mut w = world();
            w.defer_reads = defer;
            let (x, y) = w.pair(nr::SOCKET_CREATE);
            let (px, py) = w.pair(nr::SOCKET_CREATE);
            let data = pattern(len, 3);
            // the source: three buffers with an empty one between, in pieces of the data
            let (a, b) = (len / 3, len * 2 / 3);
            let src = [
                (BASE, a as u64),
                (BASE + 0x100, 0),
                (BASE + 0x6000, (b - a) as u64),
                (BASE + 0xB000, (len - b) as u64),
            ];
            w.poke(BASE, &data[..a]);
            w.poke(BASE + 0x6000, &data[a..b]);
            w.poke(BASE + 0xB000, &data[b..]);
            let args = vec_args(&mut w, x, 0, &src);
            assert_eq!(
                w.ok(nr::SOCKET_WRITEV, args).0,
                Some(len as u64),
                "len {len}"
            );
            // the plain write of the joined bytes
            w.poke(BASE, &data);
            assert_eq!(
                w.ok(nr::SOCKET_WRITE, [px, BASE, len as u64, 0, 0, 0]).0,
                Some(len as u64)
            );
            let (i, pi) = (socket_info(&mut w, y), socket_info(&mut w, py));
            assert_eq!(i, pi, "len {len}: the same state at the receiving ends");
            assert_eq!((i.written, i.queued), (len as u64, len as u64));
            if len == 0 {
                continue;
            }
            // the vectored read into three buffers with a gap between them, and the plain read of as many bytes
            let dst = [(BASE, 7u64), (BASE + 0x100, 0), (BASE + 0x6000, 30000)];
            let args = vec_args(&mut w, y, 0, &dst);
            let want = len.min(7 + 30000);
            assert_eq!(
                w.ok(nr::SOCKET_READV, args).0,
                Some(want as u64),
                "len {len}"
            );
            let mut got = w.peek(BASE, 7.min(want));
            if want > 7 {
                got.extend(w.peek(BASE + 0x6000, want - 7));
            }
            assert_eq!(
                w.ok(nr::SOCKET_READ, [py, BASE + 0x8000, want as u64, 0, 0, 0])
                    .0,
                Some(want as u64)
            );
            let plain = w.peek(BASE + 0x8000, want);
            assert_eq!(
                got, plain,
                "len {len}: the joined bytes are the plain read's"
            );
            assert_eq!(got, &data[..want]);
            let (i, pi) = (socket_info(&mut w, y), socket_info(&mut w, py));
            assert_eq!(i, pi);
            assert_eq!((i.read, i.queued), (want as u64, (len - want) as u64));
        }
    }
}

#[test]
fn the_vectored_calls_check_in_the_order_the_spec_gives() {
    let mut w = world();
    let (x, y) = w.pair(nr::SOCKET_CREATE);
    let ch = w.pair(nr::CHANNEL_CREATE).0;
    let garbage = [0x999, 0x10, 32, 0, 0, 0];
    assert_eq!(
        w.err(nr::SOCKET_WRITEV, garbage),
        Status::BadHandle,
        "the handle first, whatever the record"
    );
    assert_eq!(w.err(nr::SOCKET_READV, garbage), Status::BadHandle);
    let bad_rec = [ch, 0x10, 31, 0, 0, 0];
    assert_eq!(w.err(nr::SOCKET_WRITEV, bad_rec), Status::WrongType);
    assert_eq!(w.err(nr::SOCKET_READV, bad_rec), Status::WrongType);
    let wo = w.narrow(x, Rights::WRITE);
    let ro = w.narrow(y, Rights::READ);
    assert_eq!(
        w.err(nr::SOCKET_READV, [wo, 0x10, 31, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_WRITEV, [ro, 0x10, 31, 0, 0, 0]),
        Status::AccessDenied
    );
    // then the record
    let one = [(BASE, 4u64)];
    let mut a = vec_args(&mut w, x, 0, &one);
    a[2] = 31;
    assert_eq!(
        w.err(nr::SOCKET_WRITEV, a),
        Status::InvalidArgs,
        "the record's size"
    );
    a[2] = 40;
    assert_eq!(w.err(nr::SOCKET_WRITEV, a), Status::InvalidArgs);
    a[2] = 32;
    a[1] = 0x10;
    assert_eq!(
        w.err(nr::SOCKET_WRITEV, a),
        Status::InvalidArgs,
        "a record that is not the caller's memory"
    );
    let mut a = vec_args(&mut w, x, 0, &one);
    w.poke(REC, &2u64.to_le_bytes());
    assert_eq!(
        w.err(nr::SOCKET_WRITEV, a),
        Status::InvalidArgs,
        "a version the kernel does not know"
    );
    a = vec_args(&mut w, x, 1 << 9, &one);
    assert_eq!(
        w.err(nr::SOCKET_WRITEV, a),
        Status::InvalidArgs,
        "a flag it does not know"
    );
    a = vec_args(&mut w, y, 1 << 9, &one);
    assert_eq!(w.err(nr::SOCKET_READV, a), Status::InvalidArgs);
    // the vector's own memory
    let mut r = Vec::new();
    for x in [1u64, 0x10, 1, 0] {
        r.extend_from_slice(&x.to_le_bytes());
    }
    w.poke(REC, &r);
    assert_eq!(
        w.err(nr::SOCKET_WRITEV, [x, REC, 32, 0, 0, 0]),
        Status::InvalidArgs,
        "a vector that is not the caller's memory"
    );
    // the total
    let big = [(BASE, SOCKET_IO_MAX as u64), (BASE, 1)];
    a = vec_args(&mut w, x, 0, &big);
    assert_eq!(w.err(nr::SOCKET_WRITEV, a), Status::TooBig);
    a = vec_args(&mut w, y, 0, &big);
    assert_eq!(w.err(nr::SOCKET_READV, a), Status::TooBig);
    let exact = [(BASE, SOCKET_IO_MAX as u64)];
    a = vec_args(&mut w, x, 0, &exact);
    assert_eq!(
        w.ok(nr::SOCKET_WRITEV, a).0,
        Some(SOCKET_IO_MAX as u64),
        "64 KiB in all is one write's"
    );
    // all or nothing
    let two = [(BASE, PIPE_BUF as u64), (BASE + 0x2000, 1)];
    a = vec_args(&mut w, x, abi::socket_write_flags::ATOMIC, &two);
    assert_eq!(
        w.err(nr::SOCKET_WRITEV, a),
        Status::InvalidArgs,
        "ATOMIC is for up to PIPE_BUF in all"
    );
    let (x2, y2) = w.pair(nr::SOCKET_CREATE);
    let pieces = [(BASE, 100u64), (BASE + 0x2000, 100)];
    a = vec_args(&mut w, x2, abi::socket_write_flags::ATOMIC, &pieces);
    assert_eq!(w.ok(nr::SOCKET_WRITEV, a).0, Some(200));
    assert_eq!(socket_info(&mut w, y2).written, 200);
}

#[test]
fn a_bad_buffer_in_the_vector_moves_nothing() {
    let mut w = world();
    let (x, y) = w.pair(nr::SOCKET_CREATE);
    w.poke(BASE, &pattern(300, 1));
    let a = vec_args(&mut w, x, 0, &[(BASE, 100), (0x10, 100)]);
    assert_eq!(w.err(nr::SOCKET_WRITEV, a), Status::InvalidArgs);
    assert_eq!(socket_info(&mut w, y).written, 0, "nothing queued");
    // a read whose second buffer is not writable takes nothing
    w.ok(nr::SOCKET_WRITE, [x, BASE, 300, 0, 0, 0]);
    let a = vec_args(&mut w, y, 0, &[(BASE + 0x1000, 100), (0x10, 100)]);
    assert_eq!(w.err(nr::SOCKET_READV, a), Status::InvalidArgs);
    let i = socket_info(&mut w, y);
    assert_eq!((i.read, i.queued), (0, 300), "a failed copy takes nothing");
    let a = vec_args(&mut w, y, 0, &[(BASE + 0x1000, 300)]);
    assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(300));
}

/// D35 (ABI 41.4): a read UP TO a stream position delivers at most the bytes before it, whoever has read since the caller counted: none, and a success of 0, when the end has read that
/// far (before SHOULD_WAIT and PEER_CLOSED); position bits with no UPTO are INVALID_ARGS; a peek is bounded the same way.
#[test]
fn a_read_up_to_a_position_stops_there() {
    use abi::socket_read_flags::{upto, PEEK};
    let mut w = world();
    let (x, y) = w.pair(nr::SOCKET_CREATE);
    let data = pattern(300, 7);
    w.poke(BASE, &data);
    w.ok(nr::SOCKET_WRITE, [x, BASE, 300, 0, 0, 0]);
    let dst = BASE + 0x2000;
    // a buffer for 200, a bound at 100: the first 100
    let a = vec_args(&mut w, y, upto(100), &[(dst, 200)]);
    assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(100));
    assert_eq!(w.peek(dst, 100), &data[..100]);
    assert_eq!(socket_info(&mut w, y).read, 100);
    // the end has read that far (or farther): no byte, and no error, nothing taken
    for pos in [100u64, 50, 0] {
        let a = vec_args(&mut w, y, upto(pos), &[(dst, 100)]);
        assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(0), "up to {pos}");
        let a = vec_args(&mut w, y, upto(pos) | PEEK, &[(dst, 100)]);
        assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(0), "a peek up to {pos}");
    }
    assert_eq!(socket_info(&mut w, y).read, 100, "nothing was taken");
    // a peek is bounded, and takes nothing; a read after another holder's read starts where the end is and still stops at the bound
    let a = vec_args(&mut w, y, upto(160) | PEEK, &[(dst + 0x400, 500)]);
    assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(60));
    assert_eq!(w.peek(dst + 0x400, 60), &data[100..160]);
    let a = vec_args(&mut w, y, 0, &[(dst, 20)]);
    assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(20));
    let a = vec_args(&mut w, y, upto(160), &[(dst, 500)]);
    assert_eq!(
        w.ok(nr::SOCKET_READV, a).0,
        Some(40),
        "from the end's count (120) to the bound"
    );
    assert_eq!(w.peek(dst, 40), &data[120..160]);
    // a bound past what is queued is the read's own: all of it
    let a = vec_args(&mut w, y, upto(1000), &[(dst, 500)]);
    assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(140));
    // empty: the bound is answered first, the right one is the read's own answer
    let a = vec_args(&mut w, y, upto(300), &[(dst, 10)]);
    assert_eq!(
        w.ok(nr::SOCKET_READV, a).0,
        Some(0),
        "read up to 300 already"
    );
    let a = vec_args(&mut w, y, upto(301), &[(dst, 10)]);
    assert_eq!(w.err(nr::SOCKET_READV, a), Status::ShouldWait);
    w.ok(nr::SOCKET_SHUTDOWN, [x, 0, 0, 0, 0, 0]);
    // (a write on the shut end is BAD_STATE, as `socket_write`'s)
    let a = vec_args(&mut w, x, 0, &[(BASE, 4)]);
    assert_eq!(w.err(nr::SOCKET_WRITEV, a), Status::BadState);
    let a = vec_args(&mut w, y, upto(5), &[(dst, 10)]);
    assert_eq!(
        w.ok(nr::SOCKET_READV, a).0,
        Some(0),
        "before PEER_CLOSED too"
    );
    let a = vec_args(&mut w, y, upto(301), &[(dst, 10)]);
    assert_eq!(w.err(nr::SOCKET_READV, a), Status::PeerClosed);
    // the position's bits mean nothing without UPTO, and the position is compared modulo 2^56
    let a = vec_args(
        &mut w,
        y,
        5 << abi::socket_read_flags::UPTO_SHIFT,
        &[(dst, 10)],
    );
    assert_eq!(w.err(nr::SOCKET_READV, a), Status::InvalidArgs);
    let a = vec_args(&mut w, y, upto((1 << 56) + 301), &[(dst, 10)]);
    assert_eq!(
        w.err(nr::SOCKET_READV, a),
        Status::PeerClosed,
        "bits above the position's width are not part of it"
    );
}

#[test]
fn a_socket_peek_copies_without_taking() {
    let mut w = world();
    let (x, y) = w.pair(nr::SOCKET_CREATE);
    let peek = abi::socket_read_flags::PEEK;
    let a = vec_args(&mut w, y, peek, &[(BASE + 0x1000, 8)]);
    assert_eq!(
        w.err(nr::SOCKET_READV, a),
        Status::ShouldWait,
        "nothing queued: a read's answer"
    );
    let data = pattern(9000, 5);
    w.poke(BASE, &data);
    w.ok(nr::SOCKET_WRITE, [x, BASE, 9000, 0, 0, 0]);
    let before = socket_info(&mut w, y);
    let sig = w.ok(nr::OBJECT_SIGNALS, [y, 0, 0, 0, 0, 0]);
    let a = vec_args(
        &mut w,
        y,
        peek,
        &[
            (BASE + 0x1_0000 - 0x4000, 3),
            (BASE + 0x1_0000 - 0x3000, 0),
            (BASE + 0x1_0000 - 0x2000, 5000),
        ],
    );
    assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(5003));
    let mut got = w.peek(BASE + 0x1_0000 - 0x4000, 3);
    got.extend(w.peek(BASE + 0x1_0000 - 0x2000, 5000));
    assert_eq!(got, &data[..5003]);
    assert_eq!(socket_info(&mut w, y), before, "a peek changes nothing");
    assert_eq!(w.ok(nr::OBJECT_SIGNALS, [y, 0, 0, 0, 0, 0]), sig);
    // the read after it takes the same bytes
    let a = vec_args(&mut w, y, 0, &[(BASE + 0x1_0000 - 0x4000, 5003)]);
    assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(5003));
    assert_eq!(w.peek(BASE + 0x1_0000 - 0x4000, 5003), &data[..5003]);
    // a peek into memory that is not writable: INVALID_ARGS, nothing lost
    let a = vec_args(&mut w, y, peek, &[(0x10, 8)]);
    assert_eq!(w.err(nr::SOCKET_READV, a), Status::InvalidArgs);
    let i = socket_info(&mut w, y);
    assert_eq!((i.read, i.queued), (5003, 9000 - 5003));
    // a peek larger than a read takes: what is queued
    let a = vec_args(&mut w, y, peek, &[(BASE + 0x2000, 20000)]);
    assert_eq!(w.ok(nr::SOCKET_READV, a).0, Some(9000 - 5003));
    w.ok(nr::SOCKET_SHUTDOWN, [x, 0, 0, 0, 0, 0]);
    assert_eq!(
        socket_info(&mut w, y).shutdown,
        abi::info::socket_shutdown::READ
    );
}

#[test]
fn a_peek_leaves_the_handles() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    let peek = abi::channel_read_flags::PEEK;
    assert_eq!(
        w.err(
            nr::CHANNEL_READ,
            [y, BASE + 0x200, 64, BASE + 0x300, 4, peek]
        ),
        Status::ShouldWait,
        "an empty queue"
    );
    w.poke(BASE, b"hello world");
    w.poke(BASE + 0x100, &e.to_le_bytes());
    w.ok(nr::CHANNEL_WRITE, [x, BASE, 11, BASE + 0x100, 1, 0]);
    w.poke(BASE + 0x300, &[0xAA; 8]);
    // the bytes, the whole size and the handle count; the handle list is not touched and the handle has not moved
    let (nb, nh) = w.ok(
        nr::CHANNEL_READ,
        [y, BASE + 0x200, 64, BASE + 0x300, 4, peek],
    );
    assert_eq!((nb, nh), (Some(11), Some(1)));
    assert_eq!(w.peek(BASE + 0x200, 11), b"hello world");
    assert_eq!(
        w.peek(BASE + 0x300, 8),
        [0xAA; 8],
        "no handle number was written"
    );
    // a buffer too small: the first bytes and the whole size, not BUFFER_TOO_SMALL
    let (nb, nh) = w.ok(
        nr::CHANNEL_READ,
        [y, BASE + 0x400, 5, BASE + 0x300, 0, peek],
    );
    assert_eq!((nb, nh), (Some(11), Some(1)));
    assert_eq!(w.peek(BASE + 0x400, 5), b"hello");
    // the flags
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, BASE, 8, BASE, 0, 1 << 9]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::CHANNEL_READ, [0x999, BASE, 8, BASE, 0, 1 << 9]),
        Status::BadHandle,
        "the handle first"
    );
    let wo = w.narrow(y, Rights::WRITE);
    assert_eq!(
        w.err(nr::CHANNEL_READ, [wo, BASE, 8, BASE, 0, peek]),
        Status::AccessDenied
    );
    // the message is still queued, first, with its handle: a read takes it
    let (nb, nh) = w.ok(nr::CHANNEL_READ, [y, BASE + 0x500, 64, BASE + 0x300, 4, 0]);
    assert_eq!((nb, nh), (Some(11), Some(1)));
    assert_eq!(w.peek(BASE + 0x500, 11), b"hello world");
    let got = u32::from_le_bytes(w.peek(BASE + 0x300, 4).try_into().unwrap());
    w.ok(nr::HANDLE_CLOSE, [u64::from(got), 0, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, BASE, 8, BASE, 0, peek]),
        Status::ShouldWait,
        "the read took it"
    );
}

#[test]
fn a_peek_answers_as_the_holders_read_does_for_a_message_that_is_held() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let big = pattern(3000, 9);
    w.poke(BASE, &big);
    w.ok(nr::CHANNEL_WRITE, [x, BASE, 3000, BASE, 0, 0]);
    // a big read held it (its bytes out, for the caller's copy)
    let (r, d) = w.call_split(
        nr::CHANNEL_READ,
        [y, BASE + 0x4000, 65536, BASE + 0xE000, 8, 0],
        None,
        true,
    );
    r.expect("handled").expect("claimed");
    let d = d.expect("left for the caller");
    let peek = abi::channel_read_flags::PEEK;
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, BASE + 0x2000, 4000, BASE, 0, peek]),
        Status::ShouldWait,
        "the only message is held: a read's answer"
    );
    w.abort(d);
    let (nb, _) = w.ok(nr::CHANNEL_READ, [y, BASE + 0x2000, 4000, BASE, 0, peek]);
    assert_eq!(nb, Some(3000));
    assert_eq!(w.peek(BASE + 0x2000, 3000), big);
}

#[test]
fn the_socket_topic_counts_every_byte() {
    let mut w = world();
    let (x, y) = w.pair(nr::SOCKET_CREATE);
    let ch = w.pair(nr::CHANNEL_CREATE).0;
    assert_eq!(
        socket_info(&mut w, y),
        abi::info::SocketInfo {
            queued: 0,
            capacity: abi::limits::SOCKET_CAPACITY_DEFAULT as u64,
            peer_room: abi::limits::SOCKET_CAPACITY_DEFAULT as u64,
            watermark: 1,
            ..Default::default()
        }
    );
    let mut total = 0u64;
    for n in [1u64, 100, 4096, 4097, 9000] {
        w.poke(BASE, &pattern(n as usize, 1));
        w.ok(nr::SOCKET_WRITE, [x, BASE, n, 0, 0, 0]);
        total += n;
        let (r, s) = (socket_info(&mut w, y), socket_info(&mut w, x));
        assert_eq!((r.written, r.read, r.queued), (total, 0, total));
        assert_eq!(
            (s.peer_written, s.peer_read),
            (total, 0),
            "SIOCOUTQ is peer_written - peer_read"
        );
    }
    w.ok(nr::SOCKET_READ, [y, BASE + 0x1000, 5000, 0, 0, 0]);
    let (r, s) = (socket_info(&mut w, y), socket_info(&mut w, x));
    assert_eq!((r.read, r.queued), (5000, total - 5000));
    assert_eq!((s.peer_read, s.peer_written), (5000, total));
    w.ok(nr::SOCKET_SET_CAPACITY, [y, 1 << 20, 0, 0, 0, 0]);
    assert_eq!(socket_info(&mut w, y).capacity, 1 << 20);
    let (cap, room, queued) = (1u64 << 20, socket_info(&mut w, x).peer_room, total - 5000);
    assert!(
        (queued..=2 * queued + 4096).contains(&(cap - room)),
        "the peer's room is its capacity less the pages it holds (a queue holds up to about twice its bytes in pages): room {room}, queued {queued}"
    );
    // the rights and kinds
    let no_inspect = w.narrow(y, Rights(Rights::SOCKET.0 & !Rights::INSPECT.0));
    assert_eq!(
        w.info(no_inspect, abi::info::SOCKET).unwrap_err(),
        Status::AccessDenied
    );
    assert_eq!(
        w.info(ch, abi::info::SOCKET).unwrap_err(),
        Status::WrongType,
        "a channel has its own topic"
    );
    assert_eq!(
        w.info(y, abi::info::TOPICS).unwrap_err(),
        Status::InvalidArgs
    );
    assert_eq!(
        w.info(y, abi::info::CHANNEL).unwrap_err(),
        Status::WrongType
    );
    // a closed peer: its figures are 0
    w.ok(nr::HANDLE_CLOSE, [x, 0, 0, 0, 0, 0]);
    let r = socket_info(&mut w, y);
    assert_eq!((r.peer_room, r.peer_written, r.peer_read), (0, 0, 0));
    assert_eq!((r.written, r.read), (total, 5000));
}

#[test]
fn a_peek_of_a_message_of_several_pages_copies_it_whole_and_a_flag_comes_before_the_total() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let big = pattern(10_000, 4);
    w.poke(BASE, &big);
    w.ok(nr::CHANNEL_WRITE, [x, BASE, 10_000, BASE, 0, 0]);
    let peek = abi::channel_read_flags::PEEK;
    let (nb, nh) = w.ok(nr::CHANNEL_READ, [y, BASE + 0x6000, 9_000, BASE, 0, peek]);
    assert_eq!(
        (nb, nh),
        (Some(10_000), Some(0)),
        "the whole size, the bytes up to the buffer"
    );
    assert_eq!(w.peek(BASE + 0x6000, 9_000), &big[..9_000]);
    assert_eq!(
        w.peek(BASE + 0x6000 + 9_000, 4),
        [0; 4],
        "nothing past max_bytes was written"
    );
    // an unknown flag is INVALID_ARGS before the vector's total is looked at
    let (s, _) = w.pair(nr::SOCKET_CREATE);
    let huge = [(BASE, SOCKET_IO_MAX as u64), (BASE, 1)];
    let a = vec_args(&mut w, s, 1 << 9, &huge);
    assert_eq!(w.err(nr::SOCKET_WRITEV, a), Status::InvalidArgs);
    let a = vec_args(&mut w, s, abi::socket_write_flags::ATOMIC, &huge);
    assert_eq!(
        w.err(nr::SOCKET_WRITEV, a),
        Status::InvalidArgs,
        "ATOMIC with more than PIPE_BUF"
    );
}

#[test]
fn a_peeking_readv_over_the_total_is_too_big_and_a_gone_peer_reads_as_shut() {
    let mut w = world();
    let (x, y) = w.pair(nr::SOCKET_CREATE);
    let huge = [(BASE, SOCKET_IO_MAX as u64), (BASE, 1)];
    let a = vec_args(&mut w, y, abi::socket_read_flags::PEEK, &huge);
    assert_eq!(
        w.err(nr::SOCKET_READV, a),
        Status::TooBig,
        "PEEK shares ATOMIC's bit but is not it"
    );
    w.ok(nr::HANDLE_CLOSE, [x, 0, 0, 0, 0, 0]);
    assert_eq!(
        socket_info(&mut w, y).shutdown,
        abi::info::socket_shutdown::READ
    );
}
