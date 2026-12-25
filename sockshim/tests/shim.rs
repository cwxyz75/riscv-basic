use sockshim::errno::*;
use sockshim::*;

#[test]
fn the_errno_table_is_the_one_in_the_spec() {
    // S9-SPEC 9.5: statuses 1 to 16
    let want = [
        (1, EINVAL),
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
    // linger: off, abort ({1,0}), anything else is EINVAL
    assert_eq!(
        set_option(SOL_SOCKET, SO_LINGER, &[int(0), int(0)].concat()),
        Ok(SetOpt::LingerAbort(false))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_LINGER, &[int(1), int(0)].concat()),
        Ok(SetOpt::LingerAbort(true))
    );
    assert_eq!(
        set_option(SOL_SOCKET, SO_LINGER, &[int(1), int(5)].concat()),
        Err(EINVAL)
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
    assert_eq!(poll_connecting(POLLOUT, false, false), 0);
    assert_eq!(poll_connecting(POLLOUT, true, false), POLLOUT);
    assert_eq!(poll_connecting(POLLOUT, true, true), POLLOUT | POLLERR);
    assert_eq!(poll_connecting(POLLIN, true, false), 0);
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
                    pending: false,
                };
                let mask = signals_to_watch(kind, want, local);
                let base = reported(events(kind, 0, local), want);
                for set in 0..1 << bits.len() {
                    let sig = (0..bits.len())
                        .filter(|i| set >> i & 1 != 0)
                        .fold(0, |m, i| m | bits[i]);
                    let got = reported(events(kind, sig, local), want);
                    assert_eq!(got & base, base, "signals only add");
                    assert_eq!(
                        got != base,
                        sig & mask != 0,
                        "{kind:?} want {want:#x} {local:?} signals {sig:#x} mask {mask:#x}"
                    );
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

/// A listener with no accept posted is readable whatever its channel says (a connection may wait in the stack's queue with nothing to
/// take it, and Linux's listener is readable while its queue is not empty), and one with an accept posted is readable as its channel is.
#[test]
fn a_listener_with_no_accept_posted_is_readable() {
    use abi::signals as s;
    let none = Local {
        pending: true,
        ..Local::default()
    };
    assert_eq!(events(Kind::Listener, 0, none) & POLLIN, POLLIN);
    assert_eq!(events(Kind::Listener, 0, Local::default()) & POLLIN, 0);
    assert_eq!(
        events(Kind::Listener, s::READABLE, Local::default()) & POLLIN,
        POLLIN
    );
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
