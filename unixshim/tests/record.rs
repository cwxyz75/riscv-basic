//! The body of a description's record (D31): round trip, and nothing that is not a record is read as one.
use unixshim::record::{decode, encode, RecState, WIRE_VERSION};
use unixshim::Addr;

fn state(local: Addr, peer: Option<Addr>, held: &[u8]) -> RecState {
    RecState {
        role: 3,
        local,
        peer,
        held: held.to_vec(),
        by_holders: held.len() % 2 == 1,
    }
}

#[test]
fn a_record_body_round_trips() {
    for s in [
        state(Addr::Unnamed, None, b""),
        state(Addr::Path(b"/tmp/x".to_vec()), Some(Addr::Unnamed), b""),
        state(
            Addr::Abstract(b"\0abc\0".to_vec()),
            Some(Addr::Path(b"/run/y".to_vec())),
            b"remnant",
        ),
        state(Addr::Unnamed, None, &[7u8; 30_000]),
    ] {
        let b = encode(&s).unwrap();
        assert_eq!(decode(&b), Some(s));
    }
}

#[test]
fn a_body_that_is_too_long_is_not_made() {
    let s = state(Addr::Unnamed, None, &vec![0u8; proto::unixrec::MAX_BODY]);
    assert_eq!(encode(&s), None);
}

#[test]
fn what_is_not_a_record_is_not_read_as_one() {
    let good = encode(&state(
        Addr::Path(b"/a".to_vec()),
        Some(Addr::Path(b"/b".to_vec())),
        b"h",
    ))
    .unwrap();
    assert!(decode(&good).is_some());
    // every truncation that cuts an address or the header
    for n in 0..good.len() - 1 {
        if n < good.len() - 1 {
            // (a cut of the held part alone is still a record: the held part is whatever follows)
            let r = decode(&good[..n]);
            if n < 5 + 4 + 4 {
                assert_eq!(r, None, "cut at {n}");
            }
        }
    }
    let mut v = good.clone();
    v[0] = WIRE_VERSION + 1;
    assert_eq!(decode(&v), None, "another version");
    let mut v = good.clone();
    v[2] = 2;
    assert_eq!(decode(&v), None, "an unknown flag");
    let mut v = good.clone();
    v[2] = 0;
    assert_eq!(decode(&v), None, "a peer's length with no peer flag");
    let mut v = good.clone();
    v[3] = 1;
    assert_eq!(decode(&v), None, "a local address shorter than the family");
    let mut v = good;
    v[5] = 9;
    assert_eq!(decode(&v), None, "a local address of another family");
}

#[test]
fn a_held_message_round_trips_and_nothing_else_is_one() {
    use unixshim::record::{decode_held, encode_held, HeldMsg};
    assert_eq!(decode_held(b""), Ok(None));
    for m in [
        HeldMsg {
            offset: 0,
            has_rights: false,
            bytes: vec![],
        },
        HeldMsg {
            offset: u64::MAX,
            has_rights: true,
            bytes: vec![1, 2, 3],
        },
    ] {
        assert_eq!(decode_held(&encode_held(&m)), Ok(Some(m)));
    }
    assert_eq!(decode_held(&[0; 8]), Err(()));
    let mut b = encode_held(&HeldMsg {
        offset: 1,
        has_rights: false,
        bytes: vec![],
    });
    b[8] = 2;
    assert_eq!(decode_held(&b), Err(()));
}
