use abi::signals;
use sockshim::{Local, POLLHUP, POLLIN, POLLOUT, POLLRDHUP};
use unixshim::errno::*;
use unixshim::*;

fn un(path: &[u8]) -> Vec<u8> {
    let mut v = AF_UNIX.to_ne_bytes().to_vec();
    v.extend_from_slice(path);
    v
}

#[test]
fn a_sockaddr_un_is_read_as_linux_reads_it() {
    // a path, with and without its NUL, and cut at the first NUL
    assert_eq!(
        parse_sockaddr_un(&un(b"/tmp/s\0")),
        Ok(Addr::Path(b"/tmp/s".to_vec()))
    );
    assert_eq!(
        parse_sockaddr_un(&un(b"/tmp/s")),
        Ok(Addr::Path(b"/tmp/s".to_vec()))
    );
    assert_eq!(
        parse_sockaddr_un(&un(b"/tmp/s\0junk")),
        Ok(Addr::Path(b"/tmp/s".to_vec()))
    );
    // the family alone is unnamed (an autobind for `bind`)
    assert_eq!(parse_sockaddr_un(&un(b"")), Ok(Addr::Unnamed));
    // an abstract name keeps every byte after the family, the NUL first, embedded NULs and a trailing one included
    assert_eq!(
        parse_sockaddr_un(&un(b"\0abc")),
        Ok(Addr::Abstract(b"\0abc".to_vec()))
    );
    assert_eq!(
        parse_sockaddr_un(&un(b"\0a\0/b\0")),
        Ok(Addr::Abstract(b"\0a\0/b\0".to_vec()))
    );
    assert_eq!(
        parse_sockaddr_un(&un(b"\0")),
        Ok(Addr::Abstract(b"\0".to_vec()))
    );
    // the longest: 108 bytes of path
    let long = vec![b'x'; SUN_PATH];
    assert_eq!(parse_sockaddr_un(&un(&long)), Ok(Addr::Path(long.clone())));
    let too_long = vec![b'x'; SUN_PATH + 1];
    assert_eq!(parse_sockaddr_un(&un(&too_long)), Err(EINVAL));
    // too short, and another family
    assert_eq!(parse_sockaddr_un(&[1]), Err(EINVAL));
    assert_eq!(parse_sockaddr_un(&[]), Err(EINVAL));
    let mut inet = un(b"/x");
    inet[..2].copy_from_slice(&2u16.to_ne_bytes());
    assert_eq!(parse_sockaddr_un(&inet), Err(EINVAL));
    // a call that needs a name refuses the unnamed address
    assert_eq!(Addr::Unnamed.named(), Err(EINVAL));
    assert!(Addr::Path(b"/x".to_vec()).named().is_ok());
}

#[test]
fn an_address_is_written_as_linux_writes_it() {
    assert_eq!(format_sockaddr_un(&Addr::Unnamed), un(b""));
    assert_eq!(
        format_sockaddr_un(&Addr::Path(b"/a/b".to_vec())),
        un(b"/a/b\0")
    );
    assert_eq!(
        format_sockaddr_un(&Addr::Abstract(b"\0xy".to_vec())),
        un(b"\0xy")
    );
    // and read back
    for a in [
        Addr::Unnamed,
        Addr::Path(b"/a/b".to_vec()),
        Addr::Abstract(b"\0xy".to_vec()),
        Addr::Abstract(b"\0".to_vec()),
    ] {
        assert_eq!(parse_sockaddr_un(&format_sockaddr_un(&a)), Ok(a.clone()));
    }
}

#[test]
fn an_abstract_name_is_a_node_named_by_its_bytes_in_hex() {
    assert_eq!(abstract_node_name(b"\0a/\xff"), b"00612fff");
    assert_eq!(abstract_node_path(b"\0x"), b"/run/.abstract/0078".to_vec());
    // distinct names are distinct nodes, the NUL-and-length rule included
    assert_ne!(abstract_node_name(b"\0"), abstract_node_name(b"\0\0"));
    // the longest name fits a component (255)
    let longest = vec![0u8; SUN_PATH];
    assert!(abstract_node_name(&longest).len() <= 255);
}

#[test]
fn socket_arguments_are_linuxs() {
    use sockshim::{SOCK_CLOEXEC, SOCK_NONBLOCK};
    assert_eq!(check_socket_args(SOCK_STREAM, 0), Ok((Ty::Stream, false)));
    assert_eq!(
        check_socket_args(SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0),
        Ok((Ty::Dgram, true))
    );
    assert_eq!(
        check_socket_args(SOCK_SEQPACKET, 0),
        Ok((Ty::SeqPacket, false))
    );
    assert_eq!(check_socket_args(SOCK_STREAM, 6), Err(EPROTONOSUPPORT));
    assert_eq!(check_socket_args(3, 0), Err(ESOCKTNOSUPPORT));
    assert_eq!(check_socket_args(0, 0), Err(ESOCKTNOSUPPORT));
    for t in [Ty::Stream, Ty::Dgram, Ty::SeqPacket] {
        assert_eq!(Ty::of_node_type(t.node_type()), Some(t));
        assert_eq!(Ty::of_socket_type(t.socket_type()), Some(t));
    }
    assert_eq!(Ty::of_node_type(0), None);
    assert_eq!(Ty::of_node_type(4), None);
}

#[test]
fn a_hello_round_trips_and_is_one_size() {
    for kind in [HelloKind::Stream, HelloKind::SeqPacket] {
        for a in [
            Addr::Unnamed,
            Addr::Path(b"/tmp/client".to_vec()),
            Addr::Abstract(b"\0client".to_vec()),
            Addr::Path(vec![b'p'; SUN_PATH]),
        ] {
            let b = encode_hello(kind, &a).unwrap();
            assert_eq!(b.len(), HELLO_BYTES);
            assert_eq!(decode_hello(&b), Some((kind, a)));
        }
    }
    assert_eq!(
        encode_hello(HelloKind::Stream, &Addr::Path(vec![b'p'; SUN_PATH + 1])),
        Err(EINVAL)
    );
    assert_eq!(HelloKind::Stream.handles(), 1);
    assert_eq!(HelloKind::SeqPacket.handles(), 1);
    assert_eq!(HelloKind::of_ty(Ty::Dgram), None);
}

#[test]
fn a_hello_that_the_writer_would_not_make_is_refused() {
    let good = encode_hello(HelloKind::Stream, &Addr::Path(b"/x".to_vec())).unwrap();
    assert!(decode_hello(&good).is_some());
    let mut b;
    // each byte of the header, set wrong
    for (at, v) in [
        (0, WIRE_VERSION + 1),
        (0, 1),
        (0, 0),
        (1, 0),
        (1, 3),
        (2, 3),
        (3, 1),
        (4, 200),
        (5, 1),
    ] {
        b = good;
        b[at] = v;
        assert_eq!(decode_hello(&b), None, "byte {at} = {v}");
    }
    // padding that is not zero
    b = good;
    b[HELLO_BYTES - 1] = 1;
    assert_eq!(decode_hello(&b), None);
    // a name that does not fit its kind: a path with a NUL, an abstract name that does not start with one, an unnamed address with a name
    for (kind, name) in [
        (1u8, &b"a\0b"[..]),
        (2, &b"ab"[..]),
        (0, &b"a"[..]),
        (1, &b""[..]),
        (2, &b""[..]),
    ] {
        b = [0; HELLO_BYTES];
        b[0] = WIRE_VERSION;
        b[1] = 1;
        b[2] = kind;
        b[4] = name.len() as u8;
        b[6..6 + name.len()].copy_from_slice(name);
        assert_eq!(decode_hello(&b), None, "kind {kind} name {name:?}");
    }
    // a wrong length
    assert_eq!(decode_hello(&good[..HELLO_BYTES - 1]), None);
    assert_eq!(decode_hello(&[]), None);
    let mut long = good.to_vec();
    long.push(0);
    assert_eq!(decode_hello(&long), None);
}

#[test]
fn a_datagram_round_trips_with_its_sender() {
    for a in [
        Addr::Unnamed,
        Addr::Path(b"/tmp/s".to_vec()),
        Addr::Abstract(b"\0s".to_vec()),
        Addr::Path(vec![b'q'; SUN_PATH]),
    ] {
        let mut m = Vec::new();
        encode_dgram_header(&a, &mut m).unwrap();
        assert!(m.len() <= DGRAM_HEADER_MAX);
        m.extend_from_slice(b"payload");
        let (got, at) = decode_dgram(&m).unwrap();
        assert_eq!(got, a);
        assert_eq!(&m[at..], b"payload");
    }
    assert_eq!(DGRAM_MAX + DGRAM_HEADER_MAX, abi::limits::MAX_MSG_BYTES);
    // an empty datagram is a message of its header alone
    let mut m = Vec::new();
    encode_dgram_header(&Addr::Unnamed, &mut m).unwrap();
    assert_eq!(decode_dgram(&m), Some((Addr::Unnamed, 4)));
}

#[test]
fn a_datagram_message_that_no_sender_would_make_is_refused() {
    assert_eq!(decode_dgram(&[]), None);
    assert_eq!(decode_dgram(&[DGRAM_VERSION, 0, 0]), None);
    assert_eq!(decode_dgram(&[DGRAM_VERSION + 2, 0, 0, 0]), None, "version");
    // (the version that says a ticket rides with the message has the same layout: SGN7)
    assert_eq!(
        decode_dgram(&[DGRAM_WITH_TICKET, 0, 0, 0]),
        Some((Addr::Unnamed, 4))
    );
    assert_eq!(decode_dgram(&[DGRAM_VERSION, 9, 0, 0]), None, "kind");
    assert_eq!(
        decode_dgram(&[DGRAM_VERSION, 1, 5, 0, b'a']),
        None,
        "name past the end"
    );
    assert_eq!(
        decode_dgram(&[DGRAM_VERSION, 1, 1, 0, 0]),
        None,
        "a path with a NUL"
    );
    assert_eq!(
        decode_dgram(&[DGRAM_VERSION, 0, 1, 0, b'a']),
        None,
        "unnamed with a name"
    );
    assert_eq!(
        decode_dgram(&[DGRAM_VERSION, 2, 1, 0, b'a']),
        None,
        "abstract with no leading NUL"
    );
    assert_eq!(
        decode_dgram(&[DGRAM_VERSION, 1, 200, 0]),
        None,
        "a name over 108"
    );
}

#[test]
fn the_backlog_is_linuxs() {
    assert_eq!(clamp_backlog(0), 0);
    assert_eq!(clamp_backlog(1), 1);
    assert_eq!(clamp_backlog(5), 5);
    assert_eq!(clamp_backlog(4096), 4096);
    assert_eq!(clamp_backlog(1_000_000), 4096);
    assert_eq!(
        clamp_backlog(-1),
        4096,
        "a negative backlog is the largest, as Linux's unsigned compare makes it"
    );
    assert_eq!(capacity_for(0, 300, 74_344), 74_344);
    assert_eq!(capacity_for(5, 300, 74_344), 74_344 + 1500);
    assert_eq!(capacity_for(u32::MAX, u64::MAX, u64::MAX), u64::MAX);
}

/// The backlog against the kernel's own channel (`kcore`): with the capacity `capacity_for` gives, the writer's end is WRITABLE while fewer than `backlog + 1` hellos are queued, a
/// connector that waits for WRITABLE queues exactly `backlog + 1`, and one that does not wait is the one the kernel still takes (the "exact to the number of processes connecting
/// at that moment" of the design); an `accept` (a read) makes room for one more. The hello carries two handles, as a stream's does.
#[test]
fn the_kernels_writable_is_the_backlog() {
    use abi::limits;
    use kcore::handle::HandleTable;
    use kcore::ipc::{self, CHANNEL_CAPACITY_MIN};
    for backlog in [0u32, 1, 2, 5, 17] {
        for handles in [1usize, 2] {
            let mut own = kcore::ipc::KOwned::new();
            let mut reg = own.cx();
            let mut table = HandleTable::new(1024);
            let (w, r) = ipc::channel_create(&mut reg, &mut table).unwrap();
            let cost = ipc::message_cost(HELLO_BYTES, handles) as u64;
            let cap = capacity_for(backlog, cost, CHANNEL_CAPACITY_MIN as u64);
            ipc::channel_set_capacity(&mut reg, &table, r, cap).unwrap();
            let hello = encode_hello(HelloKind::Stream, &Addr::Unnamed).unwrap();
            macro_rules! writable {
                () => {
                    ipc::signals_of(&reg, &table, w).unwrap() & signals::WRITABLE != 0
                };
            }
            macro_rules! send {
                () => {{
                    let mut hs = Vec::new();
                    for _ in 0..handles {
                        // (one end of a fresh pair travels; the other is kept)
                        let (a, _b) = ipc::channel_create(&mut reg, &mut table).unwrap();
                        hs.push(a);
                    }
                    ipc::channel_write(&mut reg, &mut table, w, &hello, &hs)
                }};
            }
            let mut queued = 0u32;
            // connectors that wait for WRITABLE queue backlog + 1 and no more
            while writable!() {
                send!().unwrap();
                queued += 1;
                assert!(
                    queued <= backlog + 1,
                    "backlog {backlog}: WRITABLE stayed up past the room"
                );
            }
            assert_eq!(queued, backlog + 1, "backlog {backlog}, {handles} handles");
            // a connector that passed the check together with another is still taken
            send!().unwrap();
            // an accept makes room: the kernel raises WRITABLE once the queue is back to backlog hellos
            let mut left = queued + 1;
            while left > backlog + 1 {
                assert!(!writable!(), "backlog {backlog}: full with {left}");
                ipc::channel_read(&mut reg, &mut table, r, limits::MAX_MSG_BYTES, 4).unwrap();
                left -= 1;
            }
            assert!(!writable!(), "backlog {backlog}: full with {left} queued");
            ipc::channel_read(&mut reg, &mut table, r, limits::MAX_MSG_BYTES, 4).unwrap();
            assert!(writable!(), "backlog {backlog}: an accept makes room");
        }
    }
}

fn l() -> Local {
    Local::default()
}

#[test]
fn a_message_end_is_polled_as_linux_polls_it() {
    use MsgKind::*;
    let rd = signals::READABLE;
    let wr = signals::WRITABLE;
    let gone = signals::PEER_CLOSED;
    // nothing queued, room: writable only
    assert_eq!(events(Message, 0, Some(wr), l()), POLLOUT);
    // a message waits
    assert_eq!(events(Message, rd, Some(wr), l()), POLLIN | POLLOUT);
    // an unconnected datagram socket can always send
    assert_eq!(events(Message, 0, None, l()), POLLOUT);
    // the peer shut its write side: readable (the end), a hang-up of the read half, still writable
    assert_eq!(
        events(Message, bits::PEER_SHUT_WR, Some(wr), l()),
        POLLIN | POLLRDHUP | POLLOUT
    );
    // the peer is gone: readable, writable (a send fails and does not wait), hung up
    assert_eq!(
        events(Message, gone, Some(gone), l()),
        POLLIN | POLLRDHUP | POLLOUT | POLLHUP
    );
    // the peer shut its read side: a send fails at once
    assert_eq!(events(Message, 0, Some(bits::PEER_SHUT_RD), l()), POLLOUT);
    // our own shutdowns
    let shut_rd = Local {
        shut_rd: true,
        ..l()
    };
    assert_eq!(events(Message, 0, Some(0), shut_rd), POLLIN | POLLRDHUP);
    let shut_wr = Local {
        shut_wr: true,
        ..l()
    };
    assert_eq!(events(Message, 0, Some(0), shut_wr), POLLOUT);
    let both = Local {
        shut_rd: true,
        shut_wr: true,
        ..l()
    };
    assert_eq!(
        events(Message, 0, Some(0), both),
        POLLIN | POLLRDHUP | POLLOUT | POLLHUP
    );
    // a listener: a connection waits
    assert_eq!(events(Listener, 0, None, l()), 0);
    assert_eq!(events(Listener, rd, None, l()), POLLIN);
    assert_eq!(events(Listener, gone, None, l()), 0);
}

/// A caller is woken by a signal exactly when its rising changes what it is told (the shim's own rule), on each of the two channels.
#[test]
fn the_signals_to_watch_are_those_that_change_the_answer() {
    use MsgKind::*;
    let rd = signals::READABLE;
    let wr = signals::WRITABLE;
    let gone = signals::PEER_CLOSED;
    let (rx, tx) = signals_to_watch(Message, POLLIN, true, l());
    assert_eq!(rx, rd | gone | bits::PEER_SHUT_WR);
    assert_eq!(tx, 0, "a reader of a connected end is not told of room");
    let (rx, tx) = signals_to_watch(Message, POLLOUT, true, l());
    assert_eq!(rx, gone, "the hang-up is told whatever was asked");
    assert_eq!(tx, wr | gone | bits::PEER_SHUT_RD);
    // an unconnected datagram socket has no channel to send on and is always writable
    let (rx, tx) = signals_to_watch(Message, POLLIN | POLLOUT, false, l());
    assert_eq!(rx, rd | gone | bits::PEER_SHUT_WR);
    assert_eq!(tx, 0);
    let (rx, _) = signals_to_watch(Listener, POLLIN, false, l());
    assert_eq!(rx, rd, "a listener has no hang-up to tell");
}

#[test]
fn file_statuses_become_the_errnos_of_bind_and_connect() {
    use proto::file::status as st;
    assert_eq!(bind_errno(st::EXISTS), Some(EADDRINUSE));
    assert_eq!(bind_errno(-11), Some(EOPNOTSUPP));
    assert_eq!(bind_errno(st::NOT_FOUND), Some(ENOENT));
    assert_eq!(bind_errno(st::NOT_DIRECTORY), Some(ENOTDIR));
    assert_eq!(
        bind_errno(st::QUOTA),
        None,
        "the rest is the library's own table"
    );
    // a node that is not a socket is a refusal; a name that is not there is not
    for s in [st::BAD_REQUEST, st::IS_DIRECTORY, st::IS_SOCKET] {
        assert_eq!(connect_errno(s), Some(ECONNREFUSED), "status {s}");
    }
    assert_eq!(connect_errno(st::NOT_FOUND), Some(ENOENT));
    assert_eq!(connect_errno(st::NOT_DIRECTORY), Some(ENOTDIR));
    assert_eq!(connect_errno(st::SYMLINK), Some(ELOOP));
    // a send to a closed end
    assert_eq!(write_errno(-7, true), ECONNREFUSED);
    assert_eq!(write_errno(-7, false), EPIPE);
    assert_eq!(write_errno(-6, false), EAGAIN);
    assert_eq!(write_errno(-9, false), EMSGSIZE);
    assert_eq!(write_errno(-5, false), ENOBUFS);
}
