//! The syscall layer on the host (TS3a): the error rows of the moved calls in SYSCALLS.md, run against a fake machine whose user
//! memory is one window of bytes.
use abi::limits::{MAX_MSG_BYTES, MAX_MSG_HANDLES};
use abi::rights::Rights;
use abi::status::Status;
use abi::syscall as nr;
use kcore::job::{JobId, Limits, Resource};
use ksys::wide_argument_error;

mod common;
use common::*;

#[test]
fn calls_that_are_not_these_are_left_to_the_kernel() {
    let mut w = world();
    assert!(w.call(nr::THREAD_YIELD, [0; 6]).is_none());
    assert!(w.call(nr::PROCESS_CREATE, [0; 6]).is_none());
    assert!(w.call(9999, [0; 6]).is_none());
}

#[test]
fn wide_arguments_are_refused_not_truncated_but_handles_are_full_registers() {
    // AB1: a handle is 64 bits, so a handle argument has no width rule; rights, signals and masks are 32 bits and a wider value is refused
    let big = 1u64 << 32;
    let a = |i: usize| {
        let mut a = [0u64; 6];
        a[i] = big;
        a
    };
    assert_eq!(
        wide_argument_error(nr::HANDLE_DUPLICATE, &a(1)),
        Some(Status::AccessDenied)
    );
    assert_eq!(
        wide_argument_error(nr::OBJECT_SIGNAL, &a(1)),
        Some(Status::InvalidArgs)
    );
    assert_eq!(
        wide_argument_error(nr::OBJECT_SIGNAL, &a(2)),
        Some(Status::InvalidArgs)
    );
    // handle arguments: nothing refused by width (the table says BAD_HANDLE for a value that names nothing)
    for (n, i) in [
        (nr::HANDLE_CLOSE, 0),
        (nr::HANDLE_DUPLICATE, 0),
        (nr::CHANNEL_WRITE, 0),
        (nr::PORT_BIND, 0),
        (nr::PORT_BIND, 1),
        (nr::VMO_CREATE, 1),
        (nr::OBJECT_SIGNAL, 0),
    ] {
        assert_eq!(wide_argument_error(n, &a(i)), None, "call {n} argument {i}");
        assert_eq!(
            wide_argument_error(n, &{
                let mut x = [0u64; 6];
                x[i] = u64::MAX;
                x
            }),
            None
        );
    }
    assert_eq!(wide_argument_error(nr::CHANNEL_CREATE, &[big; 6]), None);
}

#[test]
fn handles_close_duplicate_replace() {
    let mut w = world();
    let (x, _y) = w.pair(nr::CHANNEL_CREATE);
    let same = u64::from(abi::rights::Rights::SAME.0);
    assert_eq!(
        w.err(nr::HANDLE_CLOSE, [0xdead, 0, 0, 0, 0, 0]),
        Status::BadHandle
    );
    let d = w.ok(nr::HANDLE_DUPLICATE, [x, same, 0, 0, 0, 0]).0.unwrap();
    assert_ne!(d, x);
    assert_eq!(
        w.err(nr::HANDLE_DUPLICATE, [x, 0x7fff_ffff, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    let r = w.ok(nr::HANDLE_REPLACE, [d, same, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(
        w.err(nr::HANDLE_CLOSE, [d, 0, 0, 0, 0, 0]),
        Status::BadHandle
    );
    w.ok(nr::HANDLE_CLOSE, [r, 0, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::HANDLE_CLOSE, [r, 0, 0, 0, 0, 0]),
        Status::BadHandle
    );
}

#[test]
fn channel_round_trip_with_a_handle() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    w.poke(BASE, b"hello");
    w.poke(BASE + 0x100, &e.to_le_bytes());
    w.ok(nr::CHANNEL_WRITE, [x, BASE, 5, BASE + 0x100, 1, 0]);
    assert_eq!(
        w.err(nr::HANDLE_CLOSE, [e, 0, 0, 0, 0, 0]),
        Status::BadHandle,
        "the handle moved out of the sender"
    );
    let (nb, nh) = w.ok(nr::CHANNEL_READ, [y, BASE + 0x200, 64, BASE + 0x300, 4, 0]);
    assert_eq!((nb, nh), (Some(5), Some(1)));
    assert_eq!(w.peek(BASE + 0x200, 5), b"hello");
    let got = u32::from_le_bytes(w.peek(BASE + 0x300, 4).try_into().unwrap());
    w.ok(nr::HANDLE_CLOSE, [u64::from(got), 0, 0, 0, 0, 0]);
}

#[test]
fn channel_write_errors() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    assert_eq!(
        w.err(
            nr::CHANNEL_WRITE,
            [x, BASE, MAX_MSG_BYTES as u64 + 1, BASE, 0, 0]
        ),
        Status::TooBig
    );
    assert_eq!(
        w.err(
            nr::CHANNEL_WRITE,
            [x, BASE, 0, BASE, MAX_MSG_HANDLES as u64 + 1, 0]
        ),
        Status::TooBig
    );
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [x, 0x10, 4, BASE, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [x, BASE, 4, 0x10, 1, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [0x999, BASE, 4, BASE, 0, 0]),
        Status::BadHandle
    );
    // T171: a bad channel handle is BAD_HANDLE even when the buffers are bad too (the channel is looked at before anything is copied)
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [0x999, 0x10, 4, 0x10, 1, 0]),
        Status::BadHandle,
        "bad handle, bad bytes pointer and bad handle-list pointer: the handle is named first"
    );
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [0x999, 0x10, 4, BASE, 0, 0]),
        Status::BadHandle
    );
    w.poke(BASE, &0x777u32.to_le_bytes());
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [x, BASE, 0, BASE, 1, 0]),
        Status::BadHandle
    );
    w.ok(nr::HANDLE_CLOSE, [y, 0, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [x, BASE, 1, BASE, 0, 0]),
        Status::PeerClosed
    );
}

#[test]
fn channel_read_errors_lose_no_message() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, BASE, 8, BASE, 0, 0]),
        Status::ShouldWait
    );
    w.poke(BASE, b"0123456789");
    w.ok(nr::CHANNEL_WRITE, [x, BASE, 10, BASE, 0, 0]);
    let e = w
        .call(nr::CHANNEL_READ, [y, BASE + 0x200, 4, BASE + 0x300, 0, 0])
        .unwrap()
        .unwrap_err();
    assert_eq!(e, (Status::BufferTooSmall, Some(10), Some(0)));
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, 0x10, 64, BASE + 0x300, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, RO, 64, BASE + 0x300, 0, 0]),
        Status::InvalidArgs
    );
    let (nb, _) = w.ok(
        nr::CHANNEL_READ,
        [y, BASE + 0x200, u64::MAX >> 1, BASE + 0x300, 0, 0],
    );
    assert_eq!(
        nb,
        Some(10),
        "a generous declared capacity needs no generous mapping"
    );
    assert_eq!(w.peek(BASE + 0x200, 10), b"0123456789");
    w.ok(nr::HANDLE_CLOSE, [x, 0, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, BASE, 8, BASE, 0, 0]),
        Status::PeerClosed
    );
}

#[test]
fn socket_round_trip_and_errors() {
    let mut w = world();
    let (x, y) = w.pair(nr::SOCKET_CREATE);
    assert_eq!(
        w.err(nr::SOCKET_READ, [y, BASE, 8, 0, 0, 0]),
        Status::ShouldWait
    );
    w.poke(BASE, b"abcdef");
    assert_eq!(w.ok(nr::SOCKET_WRITE, [x, BASE, 6, 0, 0, 0]).0, Some(6));
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [x, 0x10, 2, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::SOCKET_READ, [y, 0x10, 8, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.ok(nr::SOCKET_READ, [y, BASE + 0x400, 4, 0, 0, 0]).0,
        Some(4),
        "a bad destination lost no data"
    );
    assert_eq!(w.peek(BASE + 0x400, 4), b"abcd");
    assert_eq!(
        w.ok(nr::SOCKET_READ, [y, BASE + 0x400, 4, 0, 0, 0]).0,
        Some(2)
    );
    let (c, _) = w.pair(nr::CHANNEL_CREATE);
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [c, BASE, 1, 0, 0, 0]),
        Status::WrongType
    );
    assert_eq!(
        w.err(nr::SOCKET_READ, [c, BASE, 1, 0, 0, 0]),
        Status::WrongType
    );
    w.ok(nr::SOCKET_SHUTDOWN, [x, 1, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [x, BASE, 1, 0, 0, 0]),
        Status::BadState
    );
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [0x55, 1, 0, 0, 0, 0]),
        Status::BadHandle
    );
}

#[test]
fn events_objects_and_ports() {
    let mut w = world();
    let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    assert_eq!(
        w.err(nr::OBJECT_SIGNAL, [0x44, 0, 1, 0, 0, 0]),
        Status::BadHandle
    );
    w.ok(nr::OBJECT_SIGNAL, [e, 0, 1 << 24, 0, 0, 0]);
    assert_eq!(
        w.ok(nr::OBJECT_SIGNALS, [e, 0, 0, 0, 0, 0])
            .0
            .map(|s| s & (1 << 24)),
        Some(1 << 24)
    );
    assert_eq!(
        w.err(nr::OBJECT_SIGNALS, [0x44, 0, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_ne!(w.basic_record(e).unwrap().koid, 0);
    assert_eq!(w.basic_record(0x44).unwrap_err(), Status::BadHandle);
    let p = w.ok(nr::PORT_CREATE, [0; 6]).0.unwrap();
    assert_eq!(
        w.err(nr::PORT_BIND, [0x44, p, 1, 1, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::PORT_UNBIND, [e, 1, 0, 0, 0, 0]),
        Status::WrongType
    );
    assert_eq!(w.err(nr::PORT_REARM, [e, 1, 0, 0, 0, 0]), Status::WrongType);
}

#[test]
fn a_full_handle_table_is_an_error() {
    let mut w = world();
    let mut seen = std::collections::BTreeSet::new();
    let mut failed = None;
    for _ in 0..100 {
        match w.call(nr::EVENT_CREATE, [0; 6]).unwrap() {
            Ok((Some(h), _)) => assert!(seen.insert(h), "handles are distinct"),
            Ok(_) => panic!("an event create returns a handle"),
            Err((s, _, _)) => {
                failed = Some(s);
                break;
            }
        }
    }
    assert_eq!(failed, Some(Status::Quota));
    assert_eq!(seen.len(), 64);
}

const SAME: u64 = Rights::SAME.0 as u64;
const SIG0: u64 = 1 << 24;

#[test]
fn every_wide_argument_is_refused_table_driven() {
    // (call, argument index, status): the whole table of `wide_argument_error`, probed one entry at a time, and a clean value passes.
    let table: &[(usize, usize, Status)] = &[
        (nr::HANDLE_DUPLICATE, 1, Status::AccessDenied),
        (nr::HANDLE_REPLACE, 1, Status::AccessDenied),
        (nr::OBJECT_SIGNAL, 1, Status::InvalidArgs),
        (nr::OBJECT_SIGNAL, 2, Status::InvalidArgs),
        (nr::OBJECT_SIGNAL_PEER, 1, Status::InvalidArgs),
        (nr::OBJECT_SIGNAL_PEER, 2, Status::InvalidArgs),
    ];
    for &(n, i, st) in table {
        let mut a = [0u64; 6];
        a[i] = 1 << 32;
        assert_eq!(
            wide_argument_error(n, &a),
            Some(st),
            "call {n} argument {i}"
        );
        a[i] = u64::from(u32::MAX);
        assert_eq!(
            wide_argument_error(n, &a),
            None,
            "call {n} argument {i} at the largest 32-bit value"
        );
    }
}

#[test]
fn channel_reply_names_its_call_by_id_and_orders_its_errors() {
    // CALL2: `channel_reply(channel, reply_id, bytes, nbytes, handles, nhandles)`. The id is a whole 64-bit word (no width check); a reply to an id that names no
    // live call is CALLER_GONE, nothing queued anywhere; a plain message of the same first word is not a call's id.
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    w.poke(BASE + 0x800, b"hello!");
    assert_eq!(
        w.err(nr::CHANNEL_REPLY, [y, 7, BASE + 0x800, 6, BASE, 0]),
        Status::CallerGone,
        "no call has that id"
    );
    assert_eq!(
        w.err(nr::CHANNEL_REPLY, [y, u64::MAX, BASE + 0x800, 6, BASE, 0]),
        Status::CallerGone,
        "the whole word is the id"
    );
    // (a plain message with the id's bytes first is not an answer to anything)
    let mut m = 7u64.to_le_bytes().to_vec();
    m.extend_from_slice(b"plain");
    w.poke(BASE + 0x900, &m);
    w.ok(nr::CHANNEL_WRITE, [x, BASE + 0x900, 13, BASE, 0, 0]);
    assert_eq!(
        w.err(nr::CHANNEL_REPLY, [y, 7, BASE + 0x800, 6, BASE, 0]),
        Status::CallerGone,
        "a message is not a call"
    );
    // nothing reached the caller's end: it is empty, and the plain message is in the server's
    assert_eq!(
        w.err(nr::CHANNEL_READ, [x, BASE + 0x100, 64, BASE + 0x200, 0, 0]),
        Status::ShouldWait,
        "nothing queued at the other end"
    );
    assert_eq!(
        w.err(nr::CHANNEL_REPLY, [y, 7, 0x10, 6, BASE, 0]),
        Status::InvalidArgs,
        "an unreadable buffer"
    );
    assert_eq!(
        w.err(nr::CHANNEL_REPLY, [0x999, 7, BASE + 0x800, 6, BASE, 0]),
        Status::BadHandle
    );
    // the peer gone: PEER_CLOSED
    w.ok(nr::HANDLE_CLOSE, [x, 0, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::CHANNEL_REPLY, [y, 7, BASE + 0x800, 6, BASE, 0]),
        Status::PeerClosed
    );
}

#[test]
fn channel_write_rights_and_handle_list_rules() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let (c, _) = w.pair(nr::CHANNEL_CREATE);
    let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    // wrong type, and a handle without WRITE
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [ev, BASE, 0, BASE, 0, 0]),
        Status::WrongType
    );
    let no_write = w.narrow(x, Rights::READ);
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [no_write, BASE, 0, BASE, 0, 0]),
        Status::AccessDenied
    );
    // a listed handle without TRANSFER
    let no_xfer = w.narrow(ev, Rights::SIGNAL);
    w.poke(BASE, &no_xfer.to_le_bytes());
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [x, BASE, 0, BASE, 1, 0]),
        Status::AccessDenied
    );
    // a handle listed twice
    let mut two = c.to_le_bytes().to_vec();
    two.extend_from_slice(&c.to_le_bytes());
    w.poke(BASE, &two);
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [x, BASE, 0, BASE, 2, 0]),
        Status::InvalidArgs
    );
    // the channel's own endpoint in the list
    w.poke(BASE, &x.to_le_bytes());
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [x, BASE, 0, BASE, 1, 0]),
        Status::NotSupported
    );
    // after all those failures every handle is still there
    for h in [x, c, ev, no_xfer] {
        assert!(
            w.call(nr::OBJECT_SIGNALS, [h, 0, 0, 0, 0, 0])
                .unwrap()
                .is_ok(),
            "handle {h} survived the failed writes"
        );
    }
    let _ = y;
}

#[test]
fn channel_write_fills_the_queue() {
    let mut w = world();
    let (x, _y) = w.pair(nr::CHANNEL_CREATE);
    let mut full = false;
    for _ in 0..100_000 {
        match w.call(nr::CHANNEL_WRITE, [x, BASE, 1, BASE, 0, 0]).unwrap() {
            Ok(_) => {}
            Err((s, _, _)) => {
                assert_eq!(s, Status::ShouldWait);
                full = true;
                break;
            }
        }
    }
    assert!(full, "a channel queue is bounded");
}

#[test]
fn channel_read_rights_handle_room_and_error_ordering() {
    let mut w = world_with(8);
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    assert_eq!(
        w.err(nr::CHANNEL_READ, [0x999, BASE, 8, BASE, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::CHANNEL_READ, [ev, BASE, 8, BASE, 0, 0]),
        Status::WrongType
    );
    let no_read = w.narrow(y, Rights::WRITE);
    assert_eq!(
        w.err(nr::CHANNEL_READ, [no_read, BASE, 8, BASE, 0, 0]),
        Status::AccessDenied
    );
    // ordering: an empty queue is SHOULD_WAIT even with a wild pointer
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, 0x10, 8, 0x10, 4, 0]),
        Status::ShouldWait
    );
    // send a message carrying one handle
    w.poke(BASE, b"msg!");
    w.poke(BASE + 0x100, &ev.to_le_bytes());
    w.ok(nr::CHANNEL_WRITE, [x, BASE, 4, BASE + 0x100, 1, 0]);
    // too small for the handle, reported with both sizes, and that wins over a bad pointer
    let e = w
        .call(nr::CHANNEL_READ, [y, 0x10, 64, 0x10, 0, 0])
        .unwrap()
        .unwrap_err();
    assert_eq!(e, (Status::BufferTooSmall, Some(4), Some(1)));
    // a bad handles pointer, with the bytes pointer good
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, BASE + 0x200, 64, 0x10, 4, 0]),
        Status::InvalidArgs
    );
    // the table has no room: the message stays queued
    let mut fill = vec![];
    while let Ok((Some(h), _)) = w.call(nr::EVENT_CREATE, [0; 6]).unwrap() {
        fill.push(h);
    }
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, BASE + 0x200, 64, BASE + 0x300, 4, 0]),
        Status::Quota
    );
    w.ok(nr::HANDLE_CLOSE, [fill[0], 0, 0, 0, 0, 0]);
    assert_eq!(
        w.ok(nr::CHANNEL_READ, [y, BASE + 0x200, 64, BASE + 0x300, 4, 0]),
        (Some(4), Some(1))
    );
}

#[test]
fn handle_duplicate_and_replace_rows() {
    let mut w = world();
    let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    assert_eq!(
        w.err(nr::HANDLE_DUPLICATE, [0x999, SAME, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::HANDLE_REPLACE, [0x999, SAME, 0, 0, 0, 0]),
        Status::BadHandle
    );
    // an unassigned bit and a right the handle lacks are both refused, the second also when the bit is assigned
    assert_eq!(
        w.err(nr::HANDLE_DUPLICATE, [ev, 1 << 30, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    let signal_only = w.narrow(ev, Rights::SIGNAL);
    assert_eq!(
        w.err(
            nr::HANDLE_DUPLICATE,
            [signal_only, u64::from(Rights::SIGNAL.0), 0, 0, 0, 0]
        ),
        Status::AccessDenied,
        "no DUPLICATE right"
    );
    let dup_wait = w.narrow(ev, Rights(Rights::DUPLICATE.0 | Rights::WAIT.0));
    assert_eq!(
        w.err(
            nr::HANDLE_DUPLICATE,
            [dup_wait, u64::from(Rights::SIGNAL.0), 0, 0, 0, 0]
        ),
        Status::AccessDenied,
        "a right it does not have"
    );
    assert_eq!(
        w.err(
            nr::HANDLE_REPLACE,
            [dup_wait, u64::from(Rights::SIGNAL.0), 0, 0, 0, 0]
        ),
        Status::AccessDenied
    );
    assert!(
        w.call(nr::OBJECT_SIGNALS, [dup_wait, 0, 0, 0, 0, 0])
            .unwrap()
            .is_ok(),
        "the handle is still valid after the failed replace"
    );
}

#[test]
fn handle_duplicate_with_a_full_table() {
    let mut w = world_with(2);
    let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    w.ok(nr::HANDLE_DUPLICATE, [ev, SAME, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::HANDLE_DUPLICATE, [ev, SAME, 0, 0, 0, 0]),
        Status::Quota
    );
}

#[test]
fn event_signal_rows() {
    let mut w = world();
    let (c, _) = w.pair(nr::CHANNEL_CREATE);
    let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    let p = w.ok(nr::PORT_CREATE, [0; 6]).0.unwrap();
    // (IPK1: a channel end's own bits are the caller's to change; a port has none)
    w.ok(nr::OBJECT_SIGNAL, [c, 0, SIG0, 0, 0, 0]);
    assert_eq!(
        w.ok(nr::OBJECT_SIGNALS, [c, 0, 0, 0, 0, 0]).0.unwrap() & SIG0,
        SIG0
    );
    assert_eq!(
        w.err(nr::OBJECT_SIGNAL, [p, 0, SIG0, 0, 0, 0]),
        Status::WrongType
    );
    let no_sig = w.narrow(ev, Rights::WAIT);
    assert_eq!(
        w.err(nr::OBJECT_SIGNAL, [no_sig, 0, SIG0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::OBJECT_SIGNAL, [ev, 0, 1, 0, 0, 0]),
        Status::InvalidArgs,
        "a set bit outside the user signals"
    );
    assert_eq!(
        w.err(nr::OBJECT_SIGNAL, [ev, 1, 0, 0, 0, 0]),
        Status::InvalidArgs,
        "a clear bit outside the user signals"
    );
    w.ok(nr::OBJECT_SIGNAL, [ev, 0, SIG0 | (1 << 31), 0, 0, 0]);
    w.ok(nr::OBJECT_SIGNAL, [ev, SIG0, 0, 0, 0, 0]);
    assert_eq!(
        w.ok(nr::OBJECT_SIGNALS, [ev, 0, 0, 0, 0, 0]).0,
        Some(1 << 31)
    );
}

/// `object_signal_peer`'s rows (IPK1): the errors in order, over the two kinds that have a peer.
#[test]
fn object_signal_peer_rows() {
    let mut w = world();
    let (c, c2) = w.pair(nr::CHANNEL_CREATE);
    let (s, s2) = w.pair(nr::SOCKET_CREATE);
    let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    let bits = SIG0;
    for (a, b) in [(c, c2), (s, s2)] {
        w.ok(nr::OBJECT_SIGNAL_PEER, [a, 0, SIG0, 0, 0, 0]);
        assert_eq!(
            w.ok(nr::OBJECT_SIGNALS, [b, 0, 0, 0, 0, 0]).0.unwrap() & bits,
            bits,
            "the other end has the bit"
        );
        assert_eq!(
            w.ok(nr::OBJECT_SIGNALS, [a, 0, 0, 0, 0, 0]).0.unwrap() & bits,
            0,
            "and this end has not"
        );
        w.ok(nr::OBJECT_SIGNAL_PEER, [a, SIG0, 0, 0, 0, 0]);
        assert_eq!(
            w.err(nr::OBJECT_SIGNAL_PEER, [a, 0, 1, 0, 0, 0]),
            Status::InvalidArgs,
            "a bit outside the user signals"
        );
        assert_eq!(
            w.err(nr::OBJECT_SIGNAL_PEER, [a, 1, 0, 0, 0, 0]),
            Status::InvalidArgs
        );
        let no_peer = w.narrow(a, Rights(Rights::WAIT.0 | Rights::SIGNAL.0));
        assert_eq!(
            w.err(nr::OBJECT_SIGNAL_PEER, [no_peer, 0, SIG0, 0, 0, 0]),
            Status::AccessDenied,
            "a_handle_without_signal_peer_is_refused"
        );
        let no_own = w.narrow(a, Rights(Rights::WAIT.0 | Rights::SIGNAL_PEER.0));
        assert_eq!(
            w.err(nr::OBJECT_SIGNAL, [no_own, 0, SIG0, 0, 0, 0]),
            Status::AccessDenied
        );
        w.ok(nr::OBJECT_SIGNAL_PEER, [no_own, 0, SIG0, 0, 0, 0]);
    }
    assert_eq!(
        w.err(nr::OBJECT_SIGNAL_PEER, [ev, 0, SIG0, 0, 0, 0]),
        Status::WrongType
    );
    assert_eq!(
        w.err(nr::OBJECT_SIGNAL_PEER, [0x44, 0, SIG0, 0, 0, 0]),
        Status::BadHandle
    );
    // (no peer: the other end's last handle is closed)
    w.ok(nr::HANDLE_CLOSE, [c2, 0, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::OBJECT_SIGNAL_PEER, [c, 0, SIG0, 0, 0, 0]),
        Status::PeerClosed
    );
}

#[test]
fn replace_wakes_the_waiters_of_the_old_handle_unless_the_negative_control_is_on() {
    for skip in [false, true] {
        let mut w = world();
        w.faults.skip_forced_touch = skip;
        let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
        // a thread waits for a signal that never comes, through the handle
        let obj = w.handles.get(abi::Handle(ev)).unwrap().obj;
        w.objs.cx().obs_admit(9).unwrap();
        let via = kcore::observe::Via {
            table: w.handles.id(),
            handle: ev,
        };
        assert!(w
            .objs
            .cx()
            .obs_register(9, obj, kcore::observe::ObsKind::Mask(SIG0 as u32), via)
            .unwrap());
        w.ok(nr::HANDLE_REPLACE, [ev, SAME, 0, 0, 0, 0]);
        let n = w.objs.cx().take_notify();
        assert_eq!(
            n.threads.try_to_vec().unwrap(),
            if skip { vec![] } else { vec![9] },
            "skip_forced_touch = {skip}"
        );
        w.objs.cx().recycle_notify(n);
    }
}

#[test]
fn socket_rows() {
    let mut w = world();
    let (x, y) = w.pair(nr::SOCKET_CREATE);
    let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    for n in [nr::SOCKET_WRITE, nr::SOCKET_READ] {
        assert_eq!(w.err(n, [0x999, BASE, 1, 0, 0, 0]), Status::BadHandle);
        assert_eq!(w.err(n, [ev, BASE, 1, 0, 0, 0]), Status::WrongType);
    }
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [ev, 1, 0, 0, 0, 0]),
        Status::WrongType
    );
    let read_only = w.narrow(x, Rights::READ);
    let write_only = w.narrow(y, Rights::WRITE);
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [read_only, BASE, 1, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_READ, [write_only, BASE, 1, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [read_only, 1, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [x, BASE, usize::MAX as u64 >> 1, 0, 0, 0]),
        Status::TooBig
    );
    assert_eq!(
        w.err(nr::SOCKET_READ, [y, BASE, usize::MAX as u64 >> 1, 0, 0, 0]),
        Status::TooBig
    );
    // zero-length reads and writes on a live socket
    assert_eq!(
        w.ok(nr::SOCKET_READ, [y, BASE, 0, 0, 0, 0]).0,
        Some(0),
        "max 0 is OK with read 0"
    );
    assert_eq!(w.ok(nr::SOCKET_WRITE, [x, BASE, 0, 0, 0, 0]).0, Some(0));
    // shutdown is idempotent; the reader sees the end after the data is gone, the writer's peer is gone when closed
    w.ok(nr::SOCKET_SHUTDOWN, [x, 1, 0, 0, 0, 0]);
    w.ok(nr::SOCKET_SHUTDOWN, [x, 1, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::SOCKET_READ, [y, BASE, 8, 0, 0, 0]),
        Status::PeerClosed
    );
    w.ok(nr::HANDLE_CLOSE, [y, 0, 0, 0, 0, 0]);
    w.ok(nr::HANDLE_CLOSE, [write_only, 0, 0, 0, 0, 0]);
    let (a, b) = w.pair(nr::SOCKET_CREATE);
    w.ok(nr::HANDLE_CLOSE, [b, 0, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [a, BASE, 1, 0, 0, 0]),
        Status::PeerClosed
    );
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [a, BASE, 0, 0, 0, 0]),
        Status::PeerClosed,
        "the zero-length probe reports a closed peer"
    );
}

/// SC3 (OD467): `socket_shutdown(socket, how)`. The errors, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (a right the named halves need), INVALID_ARGS (`how` is 0 or has
/// an unknown bit). READ shuts the **peer's** write side: the peer's writes fail with BAD_STATE, this end reads what is queued and then the end of the stream, and each end
/// shows WRITE_SHUT for its own shut write side.
#[test]
fn socket_shutdown_how_errors_and_read() {
    use abi::signals::{WRITE_CLOSED, WRITE_SHUT};
    use abi::socket_shutdown_how::{BOTH, READ, WRITE};
    let mut w = world();
    let (x, y) = w.pair(nr::SOCKET_CREATE);
    let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    // the error order
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [0x999, 0, 0, 0, 0, 0]),
        Status::BadHandle,
        "a bad handle before a bad how"
    );
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [ev, 0, 0, 0, 0, 0]),
        Status::WrongType,
        "a wrong type before a bad how"
    );
    let read_only = w.narrow(x, Rights::READ);
    let write_only = w.narrow(y, Rights::WRITE);
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [read_only, 0, 0, 0, 0, 0]),
        Status::InvalidArgs,
        "no right is asked for how = 0, so the how is what is refused"
    );
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [read_only, WRITE, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [write_only, READ, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [read_only, BOTH, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [read_only, READ | 8, 0, 0, 0, 0]),
        Status::InvalidArgs,
        "rights first for the bits it knows, then the unknown bit"
    );
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [x, 0, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [x, 4, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::SOCKET_SHUTDOWN, [x, WRITE | 1 << 40, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    // a refused call changed nothing
    w.poke(BASE, b"abc");
    assert_eq!(w.ok(nr::SOCKET_WRITE, [y, BASE, 3, 0, 0, 0]).0, Some(3));
    assert_eq!(w.ok(nr::SOCKET_WRITE, [x, BASE, 3, 0, 0, 0]).0, Some(3));
    let sig =
        |w: &mut World, h: u64| w.ok(nr::OBJECT_SIGNALS, [h, 0, 0, 0, 0, 0]).0.unwrap() as u32;
    assert_eq!(sig(&mut w, x) & (WRITE_SHUT | WRITE_CLOSED), 0);
    assert_eq!(sig(&mut w, y) & (WRITE_SHUT | WRITE_CLOSED), 0);
    // x shuts READ (twice: idempotent): y's writes fail, x reads what y wrote and then the end, y reads what x wrote
    w.ok(nr::SOCKET_SHUTDOWN, [x, READ, 0, 0, 0, 0]);
    w.ok(nr::SOCKET_SHUTDOWN, [x, READ, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [y, BASE, 1, 0, 0, 0]),
        Status::BadState,
        "after the other end's READ, a write is refused as after its own shutdown"
    );
    assert_eq!(
        w.ok(nr::SOCKET_WRITE, [x, BASE, 1, 0, 0, 0]).0,
        Some(1),
        "this end's own writes are untouched"
    );
    assert_eq!(
        sig(&mut w, y) & (WRITE_SHUT | WRITE_CLOSED),
        WRITE_SHUT,
        "y's write side is shut: y shows it"
    );
    assert_eq!(
        sig(&mut w, x) & (WRITE_SHUT | WRITE_CLOSED),
        WRITE_CLOSED,
        "x sees the other end's write side shut, and its own is not"
    );
    assert_eq!(
        w.ok(nr::SOCKET_READ, [x, BASE + 0x100, 8, 0, 0, 0]).0,
        Some(3),
        "x reads what was queued before the shutdown"
    );
    assert_eq!(
        w.err(nr::SOCKET_READ, [x, BASE + 0x100, 8, 0, 0, 0]),
        Status::PeerClosed,
        "and then the end of the stream"
    );
    assert_eq!(
        w.ok(nr::SOCKET_READ, [y, BASE + 0x100, 8, 0, 0, 0]).0,
        Some(4),
        "y still reads what x wrote (3 and 1)"
    );
    // WRITE after READ: x's write side is shut too, and y sees the stream end
    w.ok(nr::SOCKET_SHUTDOWN, [x, WRITE, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [x, BASE, 1, 0, 0, 0]),
        Status::BadState
    );
    assert_eq!(sig(&mut w, x) & WRITE_SHUT, WRITE_SHUT);
    assert_eq!(
        w.err(nr::SOCKET_READ, [y, BASE + 0x100, 8, 0, 0, 0]),
        Status::PeerClosed
    );
    // the two halves in one call
    let (a, b) = w.pair(nr::SOCKET_CREATE);
    w.ok(nr::SOCKET_SHUTDOWN, [a, BOTH, 0, 0, 0, 0]);
    for h in [a, b] {
        assert_eq!(
            w.err(nr::SOCKET_WRITE, [h, BASE, 1, 0, 0, 0]),
            Status::BadState
        );
        assert_eq!(
            w.err(nr::SOCKET_READ, [h, BASE + 0x100, 8, 0, 0, 0]),
            Status::PeerClosed
        );
        assert_eq!(sig(&mut w, h) & WRITE_SHUT, WRITE_SHUT);
    }
    // READ with the peer closed changes nothing and is not an error (the end of the stream is the close's)
    let (c, d) = w.pair(nr::SOCKET_CREATE);
    w.ok(nr::HANDLE_CLOSE, [d, 0, 0, 0, 0, 0]);
    w.ok(nr::SOCKET_SHUTDOWN, [c, READ, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::SOCKET_READ, [c, BASE + 0x100, 8, 0, 0, 0]),
        Status::PeerClosed
    );
}

#[test]
fn socket_write_fills_the_buffer() {
    let mut w = world();
    let (x, _y) = w.pair(nr::SOCKET_CREATE);
    let mut total = 0u64;
    loop {
        match w.call(nr::SOCKET_WRITE, [x, BASE, 4096, 0, 0, 0]).unwrap() {
            Ok((Some(n), _)) => total += n,
            Ok(_) => panic!("a write returns a count"),
            Err((s, _, _)) => {
                assert_eq!(s, Status::ShouldWait);
                break;
            }
        }
        assert!(total < 1 << 24, "the buffer is bounded");
    }
    assert!(total > 0);
}

#[test]
fn ports_bind_rearm_unbind_rows() {
    let mut w = world();
    let p = w.ok(nr::PORT_CREATE, [0; 6]).0.unwrap();
    let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    let (c, _) = w.pair(nr::CHANNEL_CREATE);
    // a bind that works, then every refusal
    w.ok(nr::PORT_BIND, [p, ev, SIG0, 1, 0, 0]);
    assert_eq!(
        w.err(nr::PORT_BIND, [p, ev, SIG0, 1, 0, 0]),
        Status::InvalidArgs,
        "the key is taken"
    );
    assert_eq!(
        w.err(nr::PORT_BIND, [p, 0x999, SIG0, 2, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::PORT_BIND, [ev, ev, SIG0, 2, 0, 0]),
        Status::WrongType
    );
    let no_manage = w.narrow(p, Rights::WAIT);
    assert_eq!(
        w.err(nr::PORT_BIND, [no_manage, ev, SIG0, 2, 0, 0]),
        Status::AccessDenied
    );
    let no_wait = w.narrow(ev, Rights::SIGNAL);
    assert_eq!(
        w.err(nr::PORT_BIND, [p, no_wait, SIG0, 2, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::PORT_BIND, [p, ev, 0, 2, 0, 0]),
        Status::InvalidArgs,
        "an empty mask"
    );
    assert_eq!(
        w.err(nr::PORT_BIND, [p, ev, 1 << 40, 2, 0, 0]),
        Status::InvalidArgs,
        "a mask wider than the signals"
    );
    assert_eq!(
        w.err(nr::PORT_BIND, [p, ev, 1 << 20, 2, 0, 0]),
        Status::InvalidArgs,
        "a mask bit that is not waitable"
    );
    assert_eq!(
        w.err(nr::PORT_BIND, [p, p, SIG0, 2, 0, 0]),
        Status::InvalidArgs,
        "a port cannot be bound to a port"
    );
    assert_eq!(
        w.err(nr::PORT_BIND, [p, c, 1, 3, 0xff, 0]),
        Status::InvalidArgs,
        "unknown flags"
    );
    // rearm and unbind
    w.ok(nr::PORT_REARM, [p, 1, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::PORT_REARM, [p, 99, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::PORT_UNBIND, [p, 99, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::PORT_UNBIND, [0x999, 1, 0, 0, 0, 0]),
        Status::BadHandle
    );
    w.ok(nr::PORT_UNBIND, [p, 1, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::PORT_UNBIND, [p, 1, 0, 0, 0, 0]),
        Status::InvalidArgs,
        "already unbound"
    );
}

#[test]
fn job_quota_refuses_creation_with_quota() {
    let mut w = world();
    let job = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                objects: 2,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.job = job;
    // a channel is two objects: it fits once
    w.pair(nr::CHANNEL_CREATE);
    assert_eq!(w.err(nr::CHANNEL_CREATE, [0; 6]), Status::Quota);
    assert_eq!(w.err(nr::SOCKET_CREATE, [0; 6]), Status::Quota);
    assert_eq!(w.err(nr::PORT_CREATE, [0; 6]), Status::Quota);
    assert_eq!(w.err(nr::EVENT_CREATE, [0; 6]), Status::Quota);
    // the root job is not limited
    w.job = JobId::ROOT;
    w.ok(nr::EVENT_CREATE, [0; 6]);
}

#[test]
fn queued_bytes_are_charged_to_the_job() {
    let mut w = world();
    let job = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                ipc_bytes: 64,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.job = job;
    let (x, _y) = w.pair(nr::CHANNEL_CREATE);
    let mut st = Status::Ok;
    for _ in 0..64 {
        if let Err((s, _, _)) = w
            .call(nr::CHANNEL_WRITE, [x, BASE, 32, BASE, 0, 0])
            .unwrap()
        {
            st = s;
            break;
        }
    }
    assert_eq!(st, Status::Quota, "a job's queued bytes are bounded");
}

#[test]
fn big_messages_are_copied_outside_the_call() {
    // T215: the bytes of a big write come in before the call (an unmapped source pointer is then never read), and a big read leaves its message for the caller to copy out
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let msg: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let nowhere = 0x7000_0000u64;
    let staged = ksys::Staged {
        data: msg.clone(),
        handles: Vec::new(),
    };
    let (r, _) = w.call_split(
        nr::CHANNEL_WRITE,
        [x, nowhere, 4096, 0, 0, 0],
        Some(staged),
        false,
    );
    assert!(
        r.unwrap().is_ok(),
        "the staged bytes are used, not the pointer"
    );
    // a staged write still fails on a bad handle, first
    let staged = ksys::Staged {
        data: msg.clone(),
        handles: Vec::new(),
    };
    let (r, _) = w.call_split(
        nr::CHANNEL_WRITE,
        [999, nowhere, 4096, 0, 0, 0],
        Some(staged),
        false,
    );
    assert_eq!(r.unwrap().unwrap_err().0, Status::BadHandle);
    let at = BASE + 0x2000;
    let (r, d) = w.call_split(
        nr::CHANNEL_READ,
        [y, at, 8192, at + 0x4000, 4, 0],
        None,
        true,
    );
    assert_eq!(r.unwrap().unwrap(), (Some(4096), Some(0)));
    let d = d.expect("a big message is left for the caller");
    assert_eq!((d.bytes_at, d.data(), d.handles()), (at, &msg[..], 0));
    assert_eq!(
        w.peek(at, 16),
        vec![0u8; 16],
        "nothing was copied by the call"
    );
    // (OD161) nothing was taken either: the caller copies, then commits
    assert_eq!(w.finish(d), Some(Ok((Some(4096), Some(0)))));
    assert_eq!(w.peek(at, 4096), msg);
    // a small message is copied by the call itself
    w.poke(BASE, b"small");
    w.ok(nr::CHANNEL_WRITE, [x, BASE, 5, 0, 0, 0]);
    let (r, d) = w.call_split(
        nr::CHANNEL_READ,
        [y, at, 8192, at + 0x4000, 4, 0],
        None,
        true,
    );
    assert_eq!(r.unwrap().unwrap(), (Some(5), Some(0)));
    assert!(d.is_none());
    assert_eq!(w.peek(at, 5), b"small");
    // a stream is the same
    let (s, t) = w.pair(nr::SOCKET_CREATE);
    let staged = ksys::Staged {
        data: msg.clone(),
        handles: Vec::new(),
    };
    let (r, _) = w.call_split(
        nr::SOCKET_WRITE,
        [s, nowhere, 4096, 0, 0, 0],
        Some(staged),
        false,
    );
    assert_eq!(r.unwrap().unwrap().0, Some(4096));
    let (r, d) = w.call_split(nr::SOCKET_READ, [t, at, 8192, 0, 0, 0], None, true);
    assert_eq!(r.unwrap().unwrap().0, Some(4096));
    let d = d.expect("left for the caller");
    assert_eq!(d.len(), 4096);
    assert_eq!(w.finish(d).map(|r| r.map(|x| x.0)), Some(Ok(Some(4096))));
    assert_eq!(
        w.peek(at, 4096),
        msg,
        "the pages' bytes, copied out by the caller"
    );
}

/// KLIM6: `channel_set_capacity(channel, bytes)` through the syscall layer: the errors in order (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED without READ, INVALID_ARGS below
/// `CHANNEL_CAPACITY_MIN`), the capacity applied to the end's own queue (what its peer's writes meet), and no maximum of its own.
#[test]
fn channel_set_capacity_rows() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let ev = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    let least = kcore::ipc::CHANNEL_CAPACITY_MIN as u64;
    assert_eq!(
        w.err(nr::CHANNEL_SET_CAPACITY, [0x999, least, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::CHANNEL_SET_CAPACITY, [ev, least, 0, 0, 0, 0]),
        Status::WrongType
    );
    let write_only = w.narrow(y, Rights::WRITE);
    assert_eq!(
        w.err(nr::CHANNEL_SET_CAPACITY, [write_only, 0, 0, 0, 0, 0]),
        Status::AccessDenied,
        "the right before the figure"
    );
    for bad in [0, 1, kcore::ipc::MSG_OVERHEAD as u64 + 1, least - 1] {
        assert_eq!(
            w.err(nr::CHANNEL_SET_CAPACITY, [y, bad, 0, 0, 0, 0]),
            Status::InvalidArgs,
            "{bad} bytes"
        );
    }
    // (KLIM14: the least is one maximum message with its handles; one under it is INVALID_ARGS)
    w.ok(nr::CHANNEL_SET_CAPACITY, [y, least, 0, 0, 0, 0]);
    // y's queue now holds `least` of cost: a maximum message, and then as many empty messages as the rest of it holds (IPK4: the handles' block is charged at the
    // allocator's size, a block of 8,192); one more waits
    let rest = least - kcore::ipc::message_cost(MAX_MSG_BYTES, 0) as u64;
    let empties = rest / kcore::ipc::MSG_OVERHEAD as u64;
    assert!(empties > 1);
    w.ok(nr::CHANNEL_WRITE, [x, BASE, MAX_MSG_BYTES as u64, 0, 0, 0]);
    for _ in 0..empties {
        w.ok(nr::CHANNEL_WRITE, [x, BASE, 0, 0, 0, 0]);
    }
    assert_eq!(
        w.err(nr::CHANNEL_WRITE, [x, BASE, 0, 0, 0, 0]),
        Status::ShouldWait
    );
    w.ok(nr::CHANNEL_SET_CAPACITY, [y, u64::MAX, 0, 0, 0, 0]);
}

/// IPK2: a job whose kernel-byte limit leaves room for `extra` pages of socket data beyond the two ends (each with its reserve), and the two ends of a socket it created.
fn socket_in_a_job(w: &mut World, extra: u64) -> (u64, u64) {
    let job = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.job = job;
    let ends = w.pair(nr::SOCKET_CREATE);
    let used = w.jobs.usage(job).unwrap().get(Resource::KernelBytes);
    w.jobs
        .set_limits(
            job,
            Limits {
                kernel_bytes: used + extra * abi::limits::SOCKET_PAGE_COST,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    ends
}

fn writable(w: &mut World, h: u64) -> bool {
    w.ok(nr::OBJECT_SIGNALS, [h, 0, 0, 0, 0, 0]).0.unwrap() & u64::from(abi::signals::WRITABLE) != 0
}

#[test]
fn a_socket_write_refused_for_the_quota_with_bytes_unread_is_should_wait_until_a_page_is_read() {
    // NR14 (IPK2): the reader holds bytes, so a read gives a page back: SHOULD_WAIT, WRITABLE low, and the read of a page raises it
    let mut w = world();
    let (x, y) = socket_in_a_job(&mut w, 1);
    assert_eq!(
        w.ok(nr::SOCKET_WRITE, [x, BASE, 4096, 0, 0, 0]).0,
        Some(4096)
    );
    assert!(writable(&mut w, x));
    assert_eq!(
        w.ok(nr::SOCKET_WRITE, [x, BASE, 4096, 0, 0, 0]).0,
        Some(4096),
        "the reserve"
    );
    assert!(
        !writable(&mut w, x),
        "the limit refused the page, so the end remembers"
    );
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [x, BASE, 8, 0, 0, 0]),
        Status::ShouldWait
    );
    w.ok(nr::SOCKET_READ, [y, BASE + 0x400, 4, 0, 0, 0]);
    assert!(!writable(&mut w, x), "four bytes give no page back");
    w.ok(nr::SOCKET_READ, [y, BASE + 0x400, 4096, 0, 0, 0]);
    assert!(writable(&mut w, x), "the read of a page raised WRITABLE");
}

#[test]
fn an_empty_socket_takes_a_write_at_a_spent_quota() {
    // the reserve was paid with the end: a write of up to PIPE_BUF to an empty end succeeds whatever the job has left, and QUOTA is no answer of socket_write
    let mut w = world();
    let (x, y) = socket_in_a_job(&mut w, 0);
    assert_eq!(
        w.ok(nr::SOCKET_WRITE, [x, BASE, 4096, 0, 0, 0]).0,
        Some(4096)
    );
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [x, BASE, 8, 0, 0, 0]),
        Status::ShouldWait
    );
    assert_eq!(
        w.err(nr::SOCKET_CREATE, [0; 6]),
        Status::Quota,
        "a pair that does not fit the job's limit is refused at creation, not at the first write"
    );
    w.ok(nr::SOCKET_READ, [y, BASE + 0x400, 4096, 0, 0, 0]);
    assert_eq!(w.ok(nr::SOCKET_WRITE, [x, BASE, 100, 0, 0, 0]).0, Some(100));
}

#[test]
fn a_socket_write_flags_and_set_capacity_rows() {
    use abi::limits::{PIPE_BUF, SOCKET_IO_MAX};
    let mut w = world();
    let (x, y) = w.pair(nr::SOCKET_CREATE);
    let atomic = abi::socket_write_flags::ATOMIC;
    assert_eq!(
        w.err(
            nr::SOCKET_WRITE,
            [x, BASE, PIPE_BUF as u64 + 1, atomic, 0, 0]
        ),
        Status::InvalidArgs,
        "ATOMIC is for writes up to PIPE_BUF"
    );
    assert_eq!(
        w.err(nr::SOCKET_WRITE, [x, BASE, 1, 0x80, 0, 0]),
        Status::InvalidArgs,
        "an unknown flag"
    );
    assert_eq!(
        w.err(
            nr::SOCKET_WRITE,
            [x, BASE, SOCKET_IO_MAX as u64 + 1, 0, 0, 0]
        ),
        Status::TooBig
    );
    assert_eq!(
        w.ok(nr::SOCKET_WRITE, [x, BASE, PIPE_BUF as u64, atomic, 0, 0])
            .0,
        Some(PIPE_BUF as u64)
    );
    // set_capacity: the right, the floor, no maximum, below what is queued
    let ro = w.narrow(y, Rights::WRITE);
    assert_eq!(
        w.err(nr::SOCKET_SET_CAPACITY, [ro, 4096, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_SET_CAPACITY, [y, 4095, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    w.ok(nr::SOCKET_SET_CAPACITY, [y, 4096, 0, 0, 0, 0]);
    w.ok(nr::SOCKET_SET_CAPACITY, [y, u64::MAX, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::SOCKET_SET_CAPACITY, [0x999, 4096, 0, 0, 0, 0]),
        Status::BadHandle
    );
    // T406: the third word is the flags: PEER needs WRITE (READ is the end's own), an unknown bit and a size over the writer's maximum are INVALID_ARGS
    let peer = abi::socket_capacity_flags::PEER;
    let wo = w.narrow(x, Rights::WRITE);
    let rd = w.narrow(x, Rights::READ);
    assert_eq!(
        w.err(nr::SOCKET_SET_CAPACITY, [rd, 8192, peer, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_SET_CAPACITY, [wo, 8192, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_SET_CAPACITY, [wo, 8192, peer | 2, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(
            nr::SOCKET_SET_CAPACITY,
            [wo, abi::limits::SOCKET_PEER_CAPACITY_MAX + 1, peer, 0, 0, 0]
        ),
        Status::InvalidArgs
    );
    w.ok(nr::SOCKET_SET_CAPACITY, [wo, 8192, peer, 0, 0, 0]);
    // T410: set_watermark: the right, the floor
    assert_eq!(
        w.err(nr::SOCKET_SET_WATERMARK, [ro, 4, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::SOCKET_SET_WATERMARK, [y, 0, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::SOCKET_SET_WATERMARK, [0x999, 4, 0, 0, 0, 0]),
        Status::BadHandle
    );
    w.ok(nr::SOCKET_SET_WATERMARK, [y, 4, 0, 0, 0, 0]);
}

/// STR22: the handle `pager_create_vmo` returns has no TRANSFER (the rights are `Rights::PAGER_FILE`), `handle_duplicate` cannot add it (ACCESS_DENIED), a duplicate has none either, and
/// `channel_write` of the handle or of a duplicate is ACCESS_DENIED, with the handle still held and nothing queued: a pager's VMO cannot be sent in a message.
#[test]
fn a_pagers_vmo_handle_cannot_be_listed_in_a_message_nor_given_the_right_to_be() {
    let mut w = world();
    // (`create_calls` runs `pager_create_vmo` and sees `Rights::PAGER_FILE` on what it returns; this world makes the handle with those rights, since it has no pager call)
    w.vmos.reserve_one().unwrap();
    let pv = w
        .vmos
        .create_pager_file_in(
            &mut w.jobs,
            JobId::ROOT,
            (7, None),
            1,
            (4 * 4096, 1),
            w.vmos.host_uids(1),
            0,
        )
        .unwrap();
    let vmo = kcore::ipc::vmo_object_create_with(
        &mut w.objs.cx(),
        &mut w.handles,
        pv,
        Rights::PAGER_FILE,
        &mut kcore::ipc::Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
    )
    .unwrap()
    .0;
    let rights = w.basic_record(vmo).unwrap().rights;
    assert_eq!(rights, u64::from(Rights::PAGER_FILE.0));
    assert_eq!(rights & u64::from(Rights::TRANSFER.0), 0, "no TRANSFER");
    // a duplicate cannot add the right: with it asked for, and with SAME (which is what the handle has)
    assert_eq!(
        w.err(
            nr::HANDLE_DUPLICATE,
            [vmo, u64::from(Rights::TRANSFER.0), 0, 0, 0, 0]
        ),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(
            nr::HANDLE_DUPLICATE,
            [
                vmo,
                u64::from(Rights::PAGER_FILE.0 | Rights::TRANSFER.0),
                0,
                0,
                0,
                0
            ]
        ),
        Status::AccessDenied
    );
    let dup = w
        .ok(nr::HANDLE_DUPLICATE, [vmo, SAME, 0, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(w.basic_record(dup).unwrap().rights, rights);
    let narrow = w.narrow(vmo, Rights(Rights::READ.0 | Rights::DUPLICATE.0));
    // channel_write: the handle, a duplicate, a narrowed duplicate
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    for (label, h) in [
        ("the handle", vmo),
        ("a duplicate", dup),
        ("a narrowed one", narrow),
    ] {
        w.poke(BASE, &h.to_le_bytes());
        assert_eq!(
            w.err(nr::CHANNEL_WRITE, [x, BASE, 0, BASE, 1, 0]),
            Status::AccessDenied,
            "{label}"
        );
        assert!(
            w.call(nr::OBJECT_SIGNALS, [h, 0, 0, 0, 0, 0])
                .unwrap()
                .is_ok(),
            "{label}: still held"
        );
    }
    // nothing was queued for the peer
    assert_eq!(
        w.err(nr::CHANNEL_READ, [y, BASE, 0, BASE + 0x100, 0, 0]),
        Status::ShouldWait
    );
}
