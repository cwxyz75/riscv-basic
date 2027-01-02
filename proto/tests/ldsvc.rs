//! The loader-service protocol (DL1): round trips, what is refused, and a mutation fuzz that never panics.
use falloc::FVec;
use proto::ldsvc::*;

fn encoded(r: Request<'_>, txid: u32) -> Vec<u8> {
    let mut out = FVec::new();
    r.encode_into(&mut out, txid).unwrap();
    out.to_vec()
}

#[test]
fn requests_round_trip() {
    let long = [b'a'; NAME_MAX];
    for r in [
        Request::Load(b"libm.so"),
        Request::Load(&long),
        Request::Load(b"..so"),
        Request::Clone,
    ] {
        let b = encoded(r, 0x0102_0304);
        assert!(b.len() <= MAX_REQUEST);
        assert_eq!(decode_request(&b), Ok((0x0102_0304, r)));
    }
}

#[test]
fn a_path_or_no_name_is_refused_both_ways() {
    let long = [b'a'; NAME_MAX + 1];
    for bad in [
        &b""[..],
        b".",
        b"..",
        b"/lib/libm.so",
        b"a/b",
        b"a\0b",
        &long,
    ] {
        let mut out = FVec::new();
        assert_eq!(
            Request::Load(bad).encode_into(&mut out, 1),
            Err(EncodeError::BadName)
        );
        assert!(out.is_empty());
        let mut b = vec![1, 0, 0, 0, OP_LOAD as u8, 0, 0, 0];
        b.extend_from_slice(bad);
        assert_eq!(decode_request(&b), Err(Some(1)), "{bad:?}");
    }
    let clone = encoded(Request::Clone, 9);
    let with = |at: usize, v: u8| {
        let mut b = clone.clone();
        b[at] = v;
        b
    };
    assert_eq!(decode_request(&with(4, 7)), Err(Some(9)), "an unknown op");
    assert_eq!(decode_request(&with(6, 1)), Err(Some(9)), "the zero field");
    assert_eq!(
        decode_request(&[clone.clone(), vec![b'x']].concat()),
        Err(Some(9))
    );
    assert_eq!(decode_request(&clone[..7]), Err(Some(9)));
    assert_eq!(decode_request(&clone[..3]), Err(None));
}

#[test]
fn a_reply_is_taken_only_whole_and_with_its_handle() {
    let load = Request::Load(b"libm.so");
    let ok = reply_bytes(3, status::OK, 0x4000, 123);
    let want = Reply {
        status: 0,
        offset: 0x4000,
        len: 123,
    };
    assert_eq!(decode_reply(&ok, 3, load, 1), Some(want));
    assert_eq!(decode_reply(&ok, 4, load, 1), None, "another request's");
    for n in [0, 2] {
        assert_eq!(decode_reply(&ok, 3, load, n), None, "{n} handles");
    }
    assert_eq!(decode_reply(&ok[..23], 3, load, 1), None);
    for (off, len) in [(1, 5), (0, 0), (0xffff_ffff_ffff_f000, 0x2000)] {
        assert_eq!(
            decode_reply(&reply_bytes(3, status::OK, off, len), 3, load, 1),
            None
        );
    }
    let no = reply_bytes(3, status::NOT_FOUND, 0, 0);
    assert_eq!(
        decode_reply(&no, 3, load, 0).map(|r| r.status),
        Some(status::NOT_FOUND)
    );
    assert_eq!(
        decode_reply(&no, 3, load, 1),
        None,
        "a refusal gives nothing"
    );
    assert_eq!(
        decode_reply(&reply_bytes(3, status::NOT_FOUND, 0, 1), 3, load, 0),
        None
    );
    let cloned = reply_bytes(3, status::OK, 0, 0);
    assert!(decode_reply(&cloned, 3, Request::Clone, 1).is_some());
    assert_eq!(decode_reply(&ok, 3, Request::Clone, 1), None);
}

#[test]
fn no_bytes_panic_the_decoders() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let base = encoded(Request::Load(b"libc.so"), 5);
    for _ in 0..200_000 {
        let mut b = base.clone();
        b.truncate(next() as usize % (b.len() + 1));
        for _ in 0..next() % 4 {
            if !b.is_empty() {
                let at = next() as usize % b.len();
                b[at] = next() as u8;
            }
        }
        if let Ok((txid, r)) = decode_request(&b) {
            assert_eq!(encoded(r, txid), b);
        }
        let _ = decode_reply(&b, 5, Request::Clone, next() as usize % 3);
    }
}
