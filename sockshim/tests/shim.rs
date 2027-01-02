use sockshim::errno::*;
use sockshim::*;

#[test]
fn the_errno_table_is_the_one_in_the_spec() {
    // S9-SPEC 9.5: statuses 1 to 16, then 17, 18 and (20: SC3, pending D37)
    let want = [
        (1, EINVAL),
        (18, ECONNABORTED),
        // NOT_LISTENING (SC3): this row documents the value, and cannot tell the arm from the `_ => EINVAL` fallback (both give EINVAL); the number is pinned by proto/tests/wire.rs
        (20, EINVAL),
        (2, EACCES),
        (3, EADDRINUSE),
        (4, EMSGSIZE),
        (5, ENETUNREACH),
        (6, EMFILE),
        (7, ENETDOWN),
        (8, ENOBUFS),
        (17, ENOBUFS),
        (9, EOPNOTSUPP),
        (10, ECONNREFUSED),
        (11, ETIMEDOUT),
        (12, ECONNRESET),
        (13, ENOTCONN),
        (14, EISCONN),
        (15, EHOSTUNREACH),
        (16, EINVAL),
        (-109, ENETDOWN),
    ];
    for (s, e) in want {
        assert_eq!(errno_of_status(s), e, "status {s}");
    }
    assert_eq!(errno_of_kernel(-6), EAGAIN);
    assert_eq!(errno_of_kernel(-5), ENOBUFS);
    assert_eq!(errno_of_kernel(-15), ENOBUFS, "QUOTA (OD188)");
    assert_eq!(errno_of_kernel(-7), EPIPE);
    // the Linux numbers the headers publish
    assert_eq!(
        [
            ECONNRESET,
            ECONNREFUSED,
            EADDRINUSE,
            EINPROGRESS,
            EAFNOSUPPORT,
            ENOTSOCK
        ],
        [104, 111, 98, 115, 97, 88]
    );
}

#[test]
fn socket_arguments_are_checked_as_the_spec_says() {
    assert_eq!(
        check_socket_args(2, SOCK_STREAM, 0),
        Ok((SOCK_STREAM, false))
    );
    assert_eq!(
        check_socket_args(2, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0),
        Ok((SOCK_DGRAM, true))
    );
    assert_eq!(
        check_socket_args(2, SOCK_STREAM, 6),
        Ok((SOCK_STREAM, false))
    );
    assert_eq!(check_socket_args(2, SOCK_STREAM, 17), Err(EPROTONOSUPPORT));
    assert_eq!(
        check_socket_args(10, SOCK_STREAM, 0),
        Err(EAFNOSUPPORT),
        "IPv6"
    );
    assert_eq!(
        check_socket_args(1, SOCK_STREAM, 0),
        Err(EAFNOSUPPORT),
        "AF_UNIX"
    );
    assert_eq!(check_socket_args(2, 3, 0), Err(EPROTONOSUPPORT), "SOCK_RAW");
}

#[test]
fn sockaddr_in_round_trips_and_rejects_the_wrong_family() {
    let b = format_sockaddr_in([10, 0, 2, 15], 8080);
    assert_eq!(
        &b[2..8],
        &[0x1f, 0x90, 10, 0, 2, 15],
        "port in network order, then the address"
    );
    assert_eq!(parse_sockaddr_in(&b), Ok(([10, 0, 2, 15], 8080)));
    let mut v6 = b;
    v6[0] = 10;
    assert_eq!(parse_sockaddr_in(&v6), Err(EAFNOSUPPORT));
    assert_eq!(parse_sockaddr_in(&b[..15]), Err(EINVAL));
}

#[test]
fn inet_pton_and_ntop_agree_and_are_strict() {
    for a in [
        [0, 0, 0, 0],
        [127, 0, 0, 1],
        [255, 255, 255, 255],
        [10, 0, 2, 15],
        [192, 168, 1, 100],
    ] {
        let mut buf = [0u8; 16];
        let n = inet_ntop4(a, &mut buf).unwrap();
        assert_eq!(inet_pton4(&buf[..n]), Some(a), "{:?}", &buf[..n]);
    }
    let mut buf = [0u8; 16];
    let n = inet_ntop4([1, 22, 133, 4], &mut buf).unwrap();
    assert_eq!(&buf[..n], b"1.22.133.4");
    assert_eq!(
        inet_ntop4([255, 255, 255, 255], &mut [0u8; 14]),
        None,
        "a buffer one byte short"
    );
    for bad in [
        "",
        "1.2.3",
        "1.2.3.4.5",
        "1.2.3.256",
        "01.2.3.4",
        "1..3.4",
        "a.b.c.d",
        "1.2.3.4 ",
        " 1.2.3.4",
        "1.2.3.-4",
        "1.2.3.4.",
    ] {
        assert_eq!(inet_pton4(bad.as_bytes()), None, "{bad:?}");
    }
    assert_eq!(inet_pton4(b"0.0.0.0"), Some([0; 4]));
}

fn int(v: i32) -> Vec<u8> {
    v.to_ne_bytes().to_vec()
}

fn timeval(s: i64, us: i64) -> Vec<u8> {
    [s.to_ne_bytes(), us.to_ne_bytes()].concat()
}

#[test]
fn options_are_accepted_or_refused_as_the_spec_says() {
    use opt::*;
    assert_eq!(
        set_option(SOL_SOCKET, SO_REUSEADDR, &int(1)),
        Ok(SetOpt::Accept)
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_RCVBUF, &int(32768)),
        Ok(SetOpt::RcvBuf(32768))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_SNDBUF, &int(-5)),
        Ok(SetOpt::SndBuf(0))
    );
    assert_eq!(set_option(SOL_SOCKET, SO_RCVBUF, &[1, 2]), Err(EINVAL));
    assert_eq!(
        set_option(IPPROTO_TCP, TCP_NODELAY, &int(1)),
        Ok(SetOpt::NoDelay(true))
    );
    assert_eq!(
        set_option(IPPROTO_TCP, TCP_NODELAY, &int(0)),
        Ok(SetOpt::NoDelay(false))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_RCVTIMEO, &timeval(2, 500_000)),
        Ok(SetOpt::RcvTimeoutMs(2500))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_SNDTIMEO, &timeval(0, 0)),
        Ok(SetOpt::SndTimeoutMs(0))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_RCVTIMEO, &timeval(-1, 0)),
        Err(EINVAL)
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_RCVTIMEO, &timeval(0, 1_000_000)),
        Err(EINVAL)
    );
    // linger: every value is accepted (S9-SPEC 9.4, as amended on 2026-12-20): off, abort ({1,0}), a time to wait for the peer, and Linux's reading
    // of a negative time (no wait, no abort)
    assert_eq!(
        set_option(SOL_SOCKET, SO_LINGER, &[int(0), int(0)].concat()),
        Ok(SetOpt::Linger(Linger::Off))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_LINGER, &[int(0), int(7)].concat()),
        Ok(SetOpt::Linger(Linger::Off))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_LINGER, &[int(1), int(0)].concat()),
        Ok(SetOpt::Linger(Linger::Abort))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_LINGER, &[int(1), int(5)].concat()),
        Ok(SetOpt::Linger(Linger::Wait(5)))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_LINGER, &[int(1), int(-1)].concat()),
        Ok(SetOpt::Linger(Linger::Off))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_LINGER, &int(1)),
        Err(EINVAL),
        "a struct linger is eight bytes"
    );
    // refused, never silently
    assert_eq!(
        set_option(SOL_SOCKET, SO_KEEPALIVE, &int(1)),
        Err(ENOPROTOOPT)
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_REUSEPORT, &int(1)),
        Err(ENOPROTOOPT)
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_BROADCAST, &int(1)),
        Err(ENOPROTOOPT)
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_OOBINLINE, &int(1)),
        Err(EOPNOTSUPP)
    );
    assert_eq!(
        set_option(0, 1, &int(1)),
        Err(ENOPROTOOPT),
        "IP_TOS and the like"
    );
    assert_eq!(
        set_option(IPPROTO_TCP, 4, &int(1)),
        Err(ENOPROTOOPT),
        "TCP_KEEPIDLE and the like"
    );
}

#[test]
fn poll_reports_what_the_table_says() {
    // stream: readable data, room to write, a failure
    assert_eq!(
        poll_stream(POLLIN | POLLOUT, true, true, false),
        POLLIN | POLLOUT
    );
    assert_eq!(
        poll_stream(POLLIN, true, true, false),
        POLLIN,
        "only what was asked for"
    );
    assert_eq!(poll_stream(POLLOUT, false, false, false), 0);
    assert_eq!(
        poll_stream(POLLIN, false, false, true),
        POLLERR | POLLHUP,
        "errors are always reported"
    );
    // connecting: writable when the outcome is known; a failure adds POLLERR; never readable
}

/// EPL1: the signals bound are exactly those a wait needs. For every kind, request, local state and set of signals: something to
/// report beyond what was true with no signal at all appears exactly when one of the bound signals is up. A bound signal with nothing
/// to report would make a level-triggered wait spin; a report with no bound signal would be a lost wake.
#[test]
fn the_watched_signals_are_neither_too_many_nor_too_few() {
    use abi::signals as s;
    let kinds = [
        Kind::PipeRead,
        Kind::PipeWrite,
        Kind::Duplex,
        Kind::Listener,
        Kind::Udp,
        Kind::Process,
    ];
    let asks = [POLLIN, POLLOUT, POLLRDHUP, POLLPRI, POLLRDNORM, POLLWRNORM];
    let bits = [
        s::READABLE,
        s::WRITABLE,
        s::PEER_CLOSED,
        s::WRITE_CLOSED,
        s::TERMINATED,
        s::WRITE_SHUT,
        proto::net::udp_bits::ERROR,
        proto::net::LISTENER_WAITING,
        proto::net::LISTENER_SHUT,
    ];
    for kind in kinds {
        for a in 0..1 << asks.len() {
            let want = (0..asks.len())
                .filter(|i| a >> i & 1 != 0)
                .fold(0, |w, i| w | asks[i]);
            for l in 0..8 {
                let local = Local {
                    shut_rd: l & 1 != 0,
                    shut_wr: l & 2 != 0,
                    failed: l & 4 != 0,
                };
                // (SC3: a stream's hangup is two levels together, so the levels that are up are the baseline, and only the others can rise)
                for upset in 0..8u32 {
                    let up = [s::PEER_CLOSED, s::WRITE_CLOSED, s::WRITE_SHUT]
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| upset >> i & 1 != 0)
                        .fold(0, |m, (_, b)| m | b);
                    if kind != Kind::Duplex && up != 0 {
                        continue;
                    }
                    let mask = signals_to_watch(kind, want, local, up);
                    let base = reported(events(kind, up, local), want);
                    for set in 0..1 << bits.len() {
                        let rise = (0..bits.len())
                            .filter(|i| set >> i & 1 != 0)
                            .fold(0, |m, i| m | bits[i]);
                        if rise & up != 0 {
                            continue;
                        }
                        let sig = up | rise;
                        let got = reported(events(kind, sig, local), want);
                        assert_eq!(got & base, base, "signals only add");
                        // (never too few; and too many only for the two levels of a stream's hangup, which one call can raise together)
                        let linked = s::PEER_CLOSED | s::WRITE_CLOSED | s::WRITE_SHUT;
                        let slack = if kind == Kind::Duplex { linked } else { 0 };
                        if got != base {
                            assert!(
                                rise & mask != 0,
                                "too few: {kind:?} want {want:#x} {local:?} up {up:#x} signals {sig:#x} mask {mask:#x}"
                            );
                        } else {
                            assert_eq!(
                                rise & mask & !slack,
                                0,
                                "too many: {kind:?} want {want:#x} {local:?} up {up:#x} signals {sig:#x} mask {mask:#x}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// EPL1: Linux's answers for the cases `ctest epoll` and `ctest pollmany` compare with a host.
#[test]
fn the_events_are_linuxs() {
    use abi::signals as s;
    let l = Local::default();
    let all = POLLIN | POLLOUT | POLLRDHUP;
    let of = |k, sig, local| reported(events(k, sig, local), all);
    assert_eq!(of(Kind::PipeRead, s::PEER_CLOSED, l), POLLHUP);
    assert_eq!(
        of(Kind::PipeRead, s::PEER_CLOSED | s::READABLE, l),
        POLLIN | POLLHUP
    );
    assert_eq!(of(Kind::PipeWrite, s::PEER_CLOSED, l), POLLOUT | POLLERR);
    // the peer shut down writing: no hangup; the peer closed: all of them
    assert_eq!(
        reported(events(Kind::Duplex, s::WRITE_CLOSED, l), POLLIN | POLLRDHUP),
        POLLIN | POLLRDHUP
    );
    assert_eq!(
        reported(events(Kind::Duplex, s::PEER_CLOSED, l), POLLIN | POLLRDHUP),
        POLLIN | POLLRDHUP | POLLHUP
    );
    // ours shut down too: a hangup
    let shut = Local { shut_wr: true, ..l };
    assert_eq!(of(Kind::Duplex, s::WRITE_CLOSED, shut), all | POLLHUP);
    assert_eq!(reported(events(Kind::Udp, 0, l), POLLWRNORM), POLLWRNORM);
    // DSC5: a process handle is readable when the process has ended, and nothing else it can do is an event
    assert_eq!(of(Kind::Process, 0, l), 0);
    assert_eq!(of(Kind::Process, s::TERMINATED, l), POLLIN);
    assert_eq!(of(Kind::Process, s::STOPPED, l), 0);
}

/// SKT2: a listener is readable exactly while the stack's bit on its channel says a connection waits (Linux's listener is readable while its accept queue is
/// not empty): the channel's own READABLE says nothing, and the bit is what a poll or an epoll watches.
#[test]
fn a_listener_is_readable_while_its_bit_is_up_and_not_otherwise() {
    use abi::signals as s;
    let l = Local::default();
    assert_eq!(events(Kind::Listener, 0, l) & POLLIN, 0);
    assert_eq!(events(Kind::Listener, s::READABLE, l) & POLLIN, 0);
    assert_eq!(
        events(Kind::Listener, proto::net::LISTENER_WAITING, l) & POLLIN,
        POLLIN
    );
    assert_eq!(
        events(Kind::Listener, s::PEER_CLOSED, l) & POLLHUP,
        POLLHUP,
        "the stack's death is a hangup"
    );
    // (the bit is a thing to watch for a caller that asked to read, and for no other)
    assert_eq!(
        signals_to_watch(Kind::Listener, POLLIN, l, 0) & proto::net::LISTENER_WAITING,
        proto::net::LISTENER_WAITING
    );
    assert_eq!(
        signals_to_watch(Kind::Listener, POLLOUT, l, 0) & proto::net::LISTENER_WAITING,
        0
    );
}

/// SC3: a listener a holder ended (`shutdown(SHUT_RD)`) is what Linux's is, `POLLOUT | POLLHUP` and not `POLLIN` (checked on a Linux VM), whatever else is up, and a poll that asks for any of
/// them watches the bit.
#[test]
fn a_listener_that_was_ended_is_hung_up_and_not_readable() {
    let l = Local::default();
    let up = proto::net::LISTENER_WAITING | proto::net::LISTENER_SHUT;
    let e = events(Kind::Listener, up, l);
    assert_eq!(e & (POLLIN | POLLOUT | POLLHUP), POLLOUT | POLLHUP);
    assert_eq!(
        events(Kind::Listener, proto::net::LISTENER_SHUT, l) & POLLIN,
        0
    );
    for want in [POLLIN, POLLOUT] {
        assert_ne!(
            signals_to_watch(Kind::Listener, want, l, 0) & proto::net::LISTENER_SHUT,
            0,
            "a poll for {want:#x} must hear the end of the listening"
        );
    }
}

/// NR13 (6): the stack's own TIMED_OUT (a TCP connect it gave up on) is ETIMEDOUT, and no status the stack answers is EAGAIN: only a timeout the program set
/// (SO_RCVTIMEO, SO_SNDTIMEO), which the library meets as its own deadline, gives EAGAIN (S9-SPEC as amended).
#[test]
fn only_the_programs_own_timeout_gives_eagain() {
    assert_eq!(errno_of_status(11), ETIMEDOUT);
    for s in -200..=64 {
        assert_ne!(errno_of_status(s), EAGAIN, "stack status {s}");
    }
}

// ---------------------------------------------------------------------------------------------------- SKT1: a stream's state is bits on its socket

const CONNECTED: u32 = proto::net::bits::CONNECTED;
const FAILED: u32 = proto::net::bits::CONNECT_FAILED;
const FIN: u32 = proto::net::bits::FIN;
const RESET: u32 = proto::net::bits::RESET;

/// The physical states of a stream's socket: the connect has one outcome, FIN and RESET come only to a connection that was established, and a
/// shutdown (WRITE_CLOSED) follows a bit that explains it.
fn physical(sig: u32) -> bool {
    use abi::signals as s;
    let (up, failed) = (sig & CONNECTED != 0, sig & FAILED != 0);
    !(up && failed)
        && (up || sig & (FIN | RESET) == 0)
        && (sig & s::WRITE_CLOSED == 0 || sig & (FIN | RESET) != 0)
}

/// Linux's rules for a TCP socket's poll (`tcp_poll`), written out for the stream's states, against the table: the events of every (bits, socket
/// signals) pair of the stream states a connection goes through.
#[test]
fn a_streams_events_follow_linuxs_rules_for_every_state() {
    use abi::signals as s;
    let all = POLLIN | POLLOUT | POLLRDHUP;
    let l = Local::default();
    let ev = |sig: u32| reported(events(Kind::Stream, sig, l), all);
    // connecting: nothing, whatever the socket's room (a fresh pair is writable)
    assert_eq!(ev(s::WRITABLE), 0);
    assert_eq!(ev(0), 0);
    // the connect failed (refused, unreachable, timed out): the outcome is known and it is an error; never readable
    assert_eq!(ev(FAILED | s::WRITABLE), POLLOUT | POLLERR);
    assert_eq!(ev(FAILED | s::PEER_CLOSED), POLLOUT | POLLERR);
    // the stack died while connecting: the socket peer-closed with no bit is a failed connect
    assert_eq!(ev(s::PEER_CLOSED), POLLOUT | POLLERR);
    // up, quiet
    assert_eq!(ev(CONNECTED | s::WRITABLE), POLLOUT);
    assert_eq!(ev(CONNECTED), 0, "no room, nothing to read");
    assert_eq!(ev(CONNECTED | s::WRITABLE | s::READABLE), POLLIN | POLLOUT);
    // the peer's FIN: bit first, then the end of the byte stream (the stack shuts its end): readable (end of file), RDHUP, and no error
    assert_eq!(
        ev(CONNECTED | FIN | s::WRITE_CLOSED | s::WRITABLE),
        POLLIN | POLLOUT | POLLRDHUP
    );
    // and when the stack has closed its end after a clean end
    assert_eq!(
        ev(CONNECTED | FIN | s::PEER_CLOSED),
        POLLIN | POLLOUT | POLLRDHUP | POLLHUP
    );
    // a reset: the error and the hangup, readable for what is left, writable (a write answers at once)
    assert_eq!(
        ev(CONNECTED | RESET | s::PEER_CLOSED),
        POLLIN | POLLOUT | POLLRDHUP | POLLHUP | POLLERR
    );
    // the stack died after the connection was up: neither bit, the socket peer-closed: the same as a reset
    assert_eq!(
        ev(CONNECTED | s::PEER_CLOSED),
        POLLIN | POLLOUT | POLLRDHUP | POLLHUP | POLLERR
    );
    // errors and hangups are told whether asked for or not
    assert_eq!(
        reported(
            events(Kind::Stream, CONNECTED | RESET | s::PEER_CLOSED, l),
            0
        ),
        POLLHUP | POLLERR
    );
    assert_eq!(
        reported(events(Kind::Stream, FAILED, l), POLLIN),
        POLLERR,
        "asked only for POLLIN"
    );
    // our own shutdown (SHUT_WR) after the peer's end: a hangup, as on Linux
    let shut = Local { shut_wr: true, ..l };
    assert_eq!(
        reported(
            events(Kind::Stream, CONNECTED | FIN | s::WRITE_CLOSED, shut),
            all
        ),
        all | POLLHUP
    );
}

/// The end of the byte stream and the reset, from the bits: clean with the peer's FIN seen, even if a reset followed (T404); a reset without a FIN, or a stack
/// that died, is not.
#[test]
fn the_end_of_a_stream_is_clean_with_its_fin_even_if_a_reset_followed() {
    use abi::signals as s;
    use proto::net::bits::{is_clean_end, is_reset};
    assert!(is_clean_end(CONNECTED | FIN | s::PEER_CLOSED));
    assert!(!is_reset(CONNECTED | FIN | s::PEER_CLOSED));
    assert!(!is_clean_end(CONNECTED | RESET | s::PEER_CLOSED));
    assert!(is_reset(CONNECTED | RESET | s::PEER_CLOSED));
    // a reset after the FIN (the peer's RST while its data was being read): the FIN wins for the read (the stream ended cleanly), the RESET bit stays up
    assert!(is_clean_end(CONNECTED | FIN | RESET | s::PEER_CLOSED));
    assert!(is_reset(CONNECTED | FIN | RESET));
    // the stack died: the socket peer-closed with neither bit
    assert!(is_reset(CONNECTED | s::PEER_CLOSED));
    assert!(!is_clean_end(CONNECTED | s::PEER_CLOSED));
    // still alive: nothing to say yet
    assert!(!is_reset(CONNECTED | s::WRITABLE));
}

/// EPL1 for a stream: with the bits and the socket's signals as they are now, the signals watched are exactly those whose rising adds something to be
/// told. A watched signal with nothing to report would spin a level-triggered wait; a report with no watched signal is a lost wake. Every pair of
/// physical states `now` before `then` (signals only rise), every request, every local state.
#[test]
fn a_streams_watched_signals_are_neither_too_many_nor_too_few() {
    use abi::signals as s;
    let bits = [
        CONNECTED,
        FAILED,
        FIN,
        RESET,
        s::READABLE,
        s::WRITABLE,
        s::PEER_CLOSED,
        s::WRITE_CLOSED,
        s::WRITE_SHUT,
    ];
    let asks = [POLLIN, POLLOUT, POLLRDHUP];
    let sig_of = |set: usize| {
        (0..bits.len())
            .filter(|i| set >> i & 1 != 0)
            .fold(0, |m, i| m | bits[i])
    };
    let mut pairs = 0u32;
    for a in 0..1 << asks.len() {
        let want = (0..asks.len())
            .filter(|i| a >> i & 1 != 0)
            .fold(0, |w, i| w | asks[i]);
        for lo in 0..4 {
            let local = Local {
                shut_rd: lo & 1 != 0,
                shut_wr: lo & 2 != 0,
                ..Local::default()
            };
            for now_set in 0..1usize << bits.len() {
                let now = sig_of(now_set);
                if !physical(now) {
                    continue;
                }
                let mask = stream_signals_to_watch(want, local, now);
                let told_now = reported(events(Kind::Stream, now, local), want);
                // no spin: with nothing to tell now, no watched signal is up
                if told_now == 0 {
                    assert_eq!(mask & now, 0, "spin: want {want:#x} {local:?} now {now:#x}");
                }
                for then_set in 0..1usize << bits.len() {
                    let then = sig_of(then_set);
                    if then_set & now_set != now_set || then == now || !physical(then) {
                        continue;
                    }
                    let rose = then & !now;
                    // (a bit is set before the end it explains: not after)
                    if now & (s::PEER_CLOSED | s::WRITE_CLOSED) != 0 && rose & (FIN | RESET) != 0 {
                        continue;
                    }
                    if now & (CONNECTED | FAILED) == 0 && rose & (FIN | RESET) != 0 {
                        continue;
                    }
                    pairs += 1;
                    let told_then = reported(events(Kind::Stream, then, local), want);
                    if told_then != told_now {
                        assert_ne!(
                            rose & mask,
                            0,
                            "lost wake: want {want:#x} {local:?} {now:#x} -> {then:#x} (mask {mask:#x})"
                        );
                    }
                }
            }
        }
    }
    assert!(pairs > 1000, "the table was walked: {pairs}");
}

/// A TCP stream that has something to report is woken for it, or told it by the look: some watched signal is up (a level binding fires at once), or the
/// report is what is true whatever the kernel's signals are (`stream_events_always`). A connect refused before the registration was made had neither: the poll waited
/// its whole timeout on a failed connect (the epoll test's "edge: refused" flake).
#[test]
fn a_stream_with_something_to_report_is_told_by_a_binding_or_the_look() {
    use abi::signals as s;
    use sockshim::stream_events_always;
    let bits = [
        CONNECTED,
        FAILED,
        FIN,
        RESET,
        s::READABLE,
        s::WRITABLE,
        s::PEER_CLOSED,
        s::WRITE_CLOSED,
        s::WRITE_SHUT,
    ];
    let mut seen_refused = false;
    for set in 0..1usize << bits.len() {
        let now = (0..bits.len())
            .filter(|i| set >> i & 1 != 0)
            .fold(0, |m, i| m | bits[i]);
        if !physical(now) {
            continue;
        }
        for want in [0, POLLIN, POLLOUT, POLLIN | POLLOUT, POLLRDHUP] {
            for lo in 0..4 {
                let local = Local {
                    shut_rd: lo & 1 != 0,
                    shut_wr: lo & 2 != 0,
                    ..Local::default()
                };
                if reported(events(Kind::Stream, now, local), want) == 0 {
                    continue;
                }
                let mask = stream_signals_to_watch(want, local, now);
                let always = reported(stream_events_always(now, local), want);
                if now == FAILED | s::PEER_CLOSED && want == POLLOUT {
                    seen_refused = true;
                    assert_eq!(mask & now, 0, "the refused connect has no watch up");
                    assert_ne!(always, 0, "a refused connect is told by the look");
                }
                assert!(
                    mask & now != 0 || always != 0,
                    "never told: want {want:#x} {local:?} signals {now:#x} (mask {mask:#x})"
                );
            }
        }
    }
    assert!(seen_refused);
}

/// SC3 (OD467): a stream end whose own write side is shut (by its `SHUT_WR`, or by the peer's `SHUT_RD`: the kernel signal WRITE_SHUT) is writable (a write does not wait: it fails with `EPIPE`)
/// and hangs up once the peer's write side is shut too; the signal is one of those to watch for `POLLOUT`, and not for `POLLIN`.
#[test]
fn a_stream_end_with_its_write_side_shut_reports_pollout() {
    use abi::signals as s;
    let l = Local::default();
    {
        let kind = Kind::Duplex;
        assert_eq!(
            events(kind, 0, l) & POLLOUT,
            0,
            "no room, no shut: not writable"
        );
        assert_ne!(events(kind, s::WRITE_SHUT, l) & POLLOUT, 0);
        assert_eq!(
            events(kind, s::WRITE_SHUT, l) & POLLHUP,
            0,
            "the read half is open"
        );
        assert_ne!(
            events(kind, s::WRITE_SHUT | s::WRITE_CLOSED, l) & POLLHUP,
            0,
            "both halves shut: a hangup, as on Linux"
        );
        assert_ne!(signals_to_watch(kind, POLLOUT, l, 0) & s::WRITE_SHUT, 0);
        // the hangup is two levels: the one that is missing is watched, whichever it is, and the one that is up is not
        assert_eq!(
            signals_to_watch(kind, 0, l, s::WRITE_SHUT) & (s::WRITE_SHUT | s::WRITE_CLOSED),
            s::WRITE_CLOSED
        );
        assert_eq!(
            signals_to_watch(kind, 0, l, s::WRITE_CLOSED) & (s::WRITE_SHUT | s::WRITE_CLOSED),
            s::WRITE_SHUT
        );
    }
    // (a pipe's end has no such bit)
    assert_eq!(events(Kind::PipeWrite, s::WRITE_SHUT, l) & POLLOUT, 0);
}

/// SKT5 (NET-SPEC 7.2): the error bit of a connected UDP endpoint's channel is `POLLERR`, whether it was asked for or not, and nothing else; it is a level the
/// stack lowers when `Query` takes the error.
#[test]
fn a_udp_sockets_error_bit_is_pollerr() {
    let l = Local::default();
    let up = proto::net::udp_bits::ERROR;
    assert_eq!(events(Kind::Udp, 0, l) & POLLERR, 0);
    assert_eq!(events(Kind::Udp, up, l) & POLLERR, POLLERR);
    assert_eq!(
        reported(events(Kind::Udp, up, l), POLLIN) & POLLERR,
        POLLERR
    );
    // the bit is watched for any request, so that a wait on a socket whose error arrives wakes
    assert_eq!(signals_to_watch(Kind::Udp, POLLIN, l, 0) & up, up);
    assert_eq!(signals_to_watch(Kind::Udp, 0, l, 0) & up, up);
    // and no other kind answers to it
    assert_eq!(events(Kind::Listener, up, l) & POLLERR, 0);
}

#[test]
fn res_options_bound_a_lookup() {
    use sockshim::resolve_bound_ms as bound;
    assert_eq!(bound(b"", 12_000), 12_000);
    assert_eq!(bound(b"rotate ndots:1", 12_000), 12_000);
    assert_eq!(bound(b"timeout:3", 12_000), 3_000);
    assert_eq!(bound(b"timeout:3 attempts:2", 12_000), 6_000);
    assert_eq!(bound(b"attempts:2 timeout:30", 12_000), 12_000);
    assert_eq!(bound(b"timeout:x", 12_000), 12_000);
    assert_eq!(bound(b"timeout:0", 12_000), 1_000);
    assert_eq!(bound(b"timeout:2\tattempts:0", 12_000), 2_000);
    assert_eq!(
        bound(b"timeout:18446744073709551615 attempts:9", 12_000),
        12_000
    );
}
