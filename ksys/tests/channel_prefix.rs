//! `channel_read` with PARTIAL (D33, ABI 41.1) through the syscall layer: the flag word and its errors, the peek's token, a read of a prefix (small, and big with its copy left to
//! the caller), what another reader sees while the prefix is held, a failed copy that leaves the whole message queued, and the rest read by a later call. The model of the
//! queue itself is `kcore/tests/channel_prefix.rs`.
use abi::channel_read_flags::{token_delivered, DELIVERED_BITS, PARTIAL, PEEK, TOKEN_SHIFT};
use abi::status::Status;
use abi::syscall as nr;

mod common;
use common::*;

const DST: u64 = BASE + 0x4000;
const DST_HANDLES: u64 = BASE + 0xE000;
const PEEKED: u64 = BASE + 0x8000;

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn send(w: &mut World, x: u64, data: &[u8], handles: &[u64]) {
    w.poke(BASE, data);
    let words: Vec<u8> = handles.iter().flat_map(|h| h.to_le_bytes()).collect();
    w.poke(BASE + 0xF000, &words);
    w.ok(
        nr::CHANNEL_WRITE,
        [
            x,
            BASE,
            data.len() as u64,
            BASE + 0xF000,
            handles.len() as u64,
            0,
        ],
    );
}

/// `channel_read` with PEEK and PARTIAL: `(bytes it has, handles, token)`, and the bytes (at most `max`).
fn peek(w: &mut World, y: u64, max: u64) -> ((u64, u64, u64), Vec<u8>) {
    let (n, a2) = w.ok(nr::CHANNEL_READ, [y, PEEKED, max, 0, 0, PEEK | PARTIAL]);
    let (n, a2) = (n.unwrap(), a2.unwrap());
    let got = w.peek(PEEKED, n.min(max) as usize);
    ((n, a2 & ((1 << TOKEN_SHIFT) - 1), a2 >> TOKEN_SHIFT), got)
}

fn part_flags(token: u64) -> u64 {
    PARTIAL | (token << TOKEN_SHIFT)
}

/// A read of a prefix as a plain (small) call.
fn read_part(w: &mut World, y: u64, token: u64, max: u64, max_handles: u64) -> (Vec<u8>, Vec<u64>) {
    let (nb, nh) = w.ok(
        nr::CHANNEL_READ,
        [y, DST, max, DST_HANDLES, max_handles, part_flags(token)],
    );
    let (nb, nh) = (nb.unwrap() as usize, nh.unwrap() as usize);
    let words = w.peek(DST_HANDLES, nh * 8);
    (
        w.peek(DST, nb),
        words
            .chunks(8)
            .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
            .collect(),
    )
}

#[test]
fn the_flag_word_is_checked_after_the_handle() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    send(&mut w, x, b"abc", &[]);
    // (BAD_HANDLE first, then the flags)
    assert_eq!(
        w.err(nr::CHANNEL_READ, [9999, DST, 8, 0, 0, 1 << 20]),
        Status::BadHandle
    );
    // a bit no version defines, a token with no PARTIAL, with PEEK alone, and with PEEK and PARTIAL (a peek names no message)
    for flags in [
        4,
        8,
        0x80,
        1 << TOKEN_SHIFT,
        PEEK | (1 << TOKEN_SHIFT),
        PEEK | PARTIAL | (1 << TOKEN_SHIFT),
    ] {
        assert_eq!(
            w.err(nr::CHANNEL_READ, [y, DST, 8, DST_HANDLES, 4, flags]),
            Status::InvalidArgs,
            "flags {flags:#x}"
        );
    }
    // the message is where it was
    let (_, _, t) = peek(&mut w, y, 0).0;
    assert_eq!(token_delivered(t), 0);
    check(&mut w);
}

fn check(w: &mut World) {
    cleanup(w);
    audit(w).unwrap();
}

#[test]
fn a_prefix_goes_with_the_handles_and_the_rest_stays_first() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    let m = pattern(600, 7);
    send(&mut w, x, &m, &[e]);
    send(&mut w, x, b"next", &[]);
    let ((len, nh, t0), bytes) = peek(&mut w, y, 16);
    assert_eq!((len, nh, token_delivered(t0)), (600, 1, 0));
    assert_eq!(bytes, m[..16]);
    // the handle slots are too few: the sizes, nothing taken (and no byte asked for is no prefix)
    assert_eq!(
        w.call(
            nr::CHANNEL_READ,
            [y, DST, 100, DST_HANDLES, 0, part_flags(t0)]
        )
        .unwrap(),
        Err((Status::BufferTooSmall, Some(600), Some(1)))
    );
    assert_eq!(
        w.call(
            nr::CHANNEL_READ,
            [y, DST, 0, DST_HANDLES, 4, part_flags(t0)]
        )
        .unwrap(),
        Err((Status::BufferTooSmall, Some(600), Some(1)))
    );
    let (bytes, hs) = read_part(&mut w, y, t0, 100, 4);
    assert_eq!((bytes, hs.len()), (m[..100].to_vec(), 1));
    // what is left: no handles, a token with 100 delivered, the old token names nothing now
    let ((len, nh, t1), bytes) = peek(&mut w, y, 4096);
    assert_eq!((len, nh, token_delivered(t1)), (500, 0, 100));
    assert_eq!(bytes, m[100..]);
    assert_eq!(
        w.err(
            nr::CHANNEL_READ,
            [y, DST, 100, DST_HANDLES, 4, part_flags(t0)]
        ),
        Status::BadState
    );
    // a token with the right count and another message's number is no better
    assert_eq!(
        w.err(
            nr::CHANNEL_READ,
            [
                y,
                DST,
                100,
                DST_HANDLES,
                4,
                part_flags(t1 ^ (1 << DELIVERED_BITS))
            ]
        ),
        Status::BadState
    );
    // a plain read of the rest is the rest (too small: its size), and the message behind it was never touched
    assert_eq!(
        w.call(nr::CHANNEL_READ, [y, DST, 499, DST_HANDLES, 4, 0])
            .unwrap(),
        Err((Status::BufferTooSmall, Some(500), Some(0)))
    );
    let (bytes, hs) = read_part(&mut w, y, t1, 4096, 0);
    assert_eq!((bytes, hs.len()), (m[100..].to_vec(), 0));
    let ((len, _, _), bytes) = peek(&mut w, y, 16);
    assert_eq!((len, &bytes[..]), (4, &b"next"[..]));
    check(&mut w);
}

#[test]
fn a_big_prefix_held_for_its_copy_is_skipped_and_leaves_the_rest_at_the_front() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    let (m1, m2) = (pattern(9000, 3), pattern(2000, 4));
    send(&mut w, x, &m1, &[e]);
    send(&mut w, x, &m2, &[]);
    let (_, _, t0) = peek(&mut w, y, 0).0;
    // reader A takes the first 5000 bytes of m1 and copies them out; the message is held, so reader B gets m2
    let (r, d) = w.call_split(
        nr::CHANNEL_READ,
        [y, DST, 5000, DST_HANDLES, 8, part_flags(t0)],
        None,
        true,
    );
    r.expect("handled").expect("claimed");
    let a = d.expect("a big read is left for the caller");
    assert_eq!((a.len(), a.handles()), (5000, 1));
    w.copy_out(&a).unwrap();
    // D34: while A holds its prefix the end is busy: another reader of prefixes is told BAD_STATE for its peek and its read (it does not look past the message: the bytes that
    // follow m1 in a stream must not be returned before its rest), and PREFIX_FREE is down; a plain reader is not held back
    let sig = |w: &mut World| w.ok(nr::OBJECT_SIGNALS, [y, 0, 0, 0, 0, 0]).0.unwrap() as u32;
    assert_eq!(
        sig(&mut w) & abi::signals::PREFIX_FREE,
        0,
        "busy: PREFIX_FREE down"
    );
    // (the stored word, which wakes the observers, is the derived one while the prefix is held: a stale PREFIX_FREE would never wake the reader that waits for it, or never stop one)
    w.objs
        .obs_audit()
        .expect("the stored words while a prefix is held");
    // a reader that waits for the level (a port bound to it) is not woken while the end is busy, and is by the commit
    let port = w.ok(nr::PORT_CREATE, [0; 6]).0.unwrap();
    w.ok(
        nr::PORT_BIND,
        [port, y, abi::signals::PREFIX_FREE as u64, 7, 0, 0],
    );
    let readable = |w: &mut World| {
        w.ok(nr::OBJECT_SIGNALS, [port, 0, 0, 0, 0, 0]).0.unwrap() as u32 & abi::signals::READABLE
    };
    assert_eq!(readable(&mut w), 0, "no packet while busy");
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, PEEKED, 0, 0, 0, PEEK | PARTIAL]),
        Status::BadState,
        "a peek of a prefix is refused while one is held"
    );
    assert_eq!(
        w.err(
            nr::CHANNEL_READ,
            [y, DST, 65536, DST_HANDLES, 8, part_flags(t0)]
        ),
        Status::BadState,
        "a read of a prefix is refused while one is held"
    );
    // (B: a plain read under the lock; m2 fits)
    let (nb, _) = w.ok(
        nr::CHANNEL_READ,
        [y, BASE + 0x2000, 65536, BASE + 0xE800, 8, 0],
    );
    assert_eq!(nb, Some(2000));
    assert_eq!(w.peek(BASE + 0x2000, 2000), m2, "B skips the held message");
    assert_eq!(w.commit(a), Some(Ok((Some(5000), Some(1)))));
    assert_ne!(
        sig(&mut w) & abi::signals::PREFIX_FREE,
        0,
        "the commit raises PREFIX_FREE"
    );
    w.objs
        .obs_audit()
        .expect("the stored words after the commit");
    assert_ne!(
        readable(&mut w),
        0,
        "the commit wakes the reader that waits for PREFIX_FREE"
    );
    assert_eq!(w.peek(DST, 5000), m1[..5000]);
    // the rest of m1 is queued, first
    let ((len, nh, t1), bytes) = peek(&mut w, y, 4096);
    assert_eq!((len, nh, token_delivered(t1)), (4000, 0, 5000));
    assert_eq!(bytes, m1[5000..]);
    let (bytes, _) = read_part(&mut w, y, t1, 65536, 0);
    assert_eq!(bytes, m1[5000..]);
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, DST, 65536, DST_HANDLES, 8, 0]),
        Status::ShouldWait
    );
    check(&mut w);
}

#[test]
fn an_aborted_prefix_leaves_the_message_whole() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    let m1 = pattern(7000, 9);
    send(&mut w, x, &m1, &[e]);
    let (_, _, t0) = peek(&mut w, y, 0).0;
    let (r, d) = w.call_split(
        nr::CHANNEL_READ,
        [y, DST, 3000, DST_HANDLES, 8, part_flags(t0)],
        None,
        true,
    );
    r.expect("handled").expect("claimed");
    let a = d.unwrap();
    // the copy failed (or its caller was killed): nothing was taken, the message is whole, first, with its handle, and its token is the one it had
    w.abort(a);
    assert_ne!(
        w.ok(nr::OBJECT_SIGNALS, [y, 0, 0, 0, 0, 0]).0.unwrap() as u32 & abi::signals::PREFIX_FREE,
        0,
        "the abort raises PREFIX_FREE"
    );
    let ((len, nh, t1), bytes) = peek(&mut w, y, 64);
    assert_eq!((len, nh, t1, &bytes[..]), (7000, 1, t0, &m1[..64]));
    let (bytes, hs) = read_part(&mut w, y, t1, 7000, 4);
    assert_eq!((bytes, hs.len()), (m1, 1));
    check(&mut w);
}
