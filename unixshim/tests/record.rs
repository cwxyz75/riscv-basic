//! The body of a description's record (D31): round trip, and nothing that is not a record is read as one.
use unixshim::record::{decode, encode, RecState, WIRE_VERSION};
use unixshim::Addr;

fn state(local: Addr, peer: Option<Addr>, by_holders: bool) -> RecState {
    RecState {
        role: 3,
        local,
        peer,
        by_holders,
    }
}

#[test]
fn a_record_body_round_trips() {
    for s in [
        state(Addr::Unnamed, None, false),
        state(Addr::Path(b"/tmp/x".to_vec()), Some(Addr::Unnamed), true),
        state(
            Addr::Abstract(b"\0abc\0".to_vec()),
            Some(Addr::Path(b"/run/y".to_vec())),
            false,
        ),
    ] {
        let b = encode(&s).unwrap();
        assert_eq!(decode(&b), Some(s));
    }
}

#[test]
fn a_body_with_something_after_the_addresses_is_not_a_record() {
    let mut b = encode(&state(Addr::Unnamed, None, false)).unwrap();
    assert!(decode(&b).is_some());
    b.push(0);
    assert_eq!(decode(&b), None);
}

#[test]
fn what_is_not_a_record_is_not_read_as_one() {
    let good = encode(&state(
        Addr::Path(b"/a".to_vec()),
        Some(Addr::Path(b"/b".to_vec())),
        false,
    ))
    .unwrap();
    assert!(decode(&good).is_some());
    // every truncation that cuts an address or the header
    for n in 0..good.len() {
        assert_eq!(decode(&good[..n]), None, "cut at {n}");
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
