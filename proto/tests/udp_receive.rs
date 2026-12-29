//! SKT5 (NET-SPEC 7.5): a datagram is received into the caller's buffer and **nothing is allocated** on the way: `proto::net::take_datagram`, the part of
//! `rt::net::Udp::try_recv_into` that reads a message, runs here with the failing allocator armed and counting.
use proto::net::{self as pn, Taken};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

#[test]
fn a_received_datagram_allocates_nothing() {
    let payload: Vec<u8> = (0..1400u32).map(|i| i as u8).collect();
    let msg = pn::encode_recv(3, [10, 0, 2, 2], 4000, &payload).unwrap();
    let notice = pn::encode_notice(pn::notice::SEND_FAILED, 7, 3).unwrap();
    let mut buf = [0u8; 2048];
    failalloc::arm();
    for _ in 0..10_000 {
        let t = pn::take_datagram(&msg, &mut buf);
        assert_eq!(
            t,
            Taken::Datagram {
                dropped: 3,
                src: [10, 0, 2, 2],
                port: 4000,
                len: 1400
            }
        );
        assert_eq!(pn::take_datagram(&notice, &mut buf), Taken::Notice);
        assert_eq!(pn::take_datagram(&[0x81, 1, 0], &mut buf), Taken::Garbled);
    }
    assert_eq!(failalloc::disarm(), 0, "no allocation on receive");
    assert_eq!(&buf[..1400], &payload[..]);
}

#[test]
fn a_short_buffer_gets_what_fits_and_the_real_length() {
    let payload: Vec<u8> = (0..100u8).collect();
    let msg = pn::encode_recv(0, [1, 2, 3, 4], 9, &payload).unwrap();
    let mut buf = [0xeeu8; 10];
    assert_eq!(
        pn::take_datagram(&msg, &mut buf),
        Taken::Datagram {
            dropped: 0,
            src: [1, 2, 3, 4],
            port: 9,
            len: 100
        }
    );
    assert_eq!(buf, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
    // an empty buffer takes nothing and still says how long the datagram was
    assert!(matches!(
        pn::take_datagram(&msg, &mut []),
        Taken::Datagram { len: 100, .. }
    ));
    // an empty datagram
    let msg = pn::encode_recv(0, [1, 2, 3, 4], 9, &[]).unwrap();
    assert!(matches!(
        pn::take_datagram(&msg, &mut buf),
        Taken::Datagram { len: 0, .. }
    ));
}
