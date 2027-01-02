//! DL9 9A: the file protocol as the `variant` feature changes it (`cargo test -p proto --features variant --test variant`). The suite's protocol-change
//! test meets only `OPEN` (a regular file is read through the File it gives); this holds the wire form of both changed operations.
#![cfg(feature = "variant")]

use proto::file::{decode_request, flags, op, rights, Request};

fn request(op: u16) -> Request<'static> {
    Request {
        txid: 7,
        op,
        flags: flags::NOFOLLOW,
        rights: rights::READ | rights::EXECUTE,
        a: 0x0102_0304_0506_0708,
        b: 0x1112_1314_1516_1718,
        payload: b"x",
    }
}

#[test]
fn the_changed_operations_are_renumbered_with_a_moved_before_rights() {
    for o in [op::OPEN, op::READ] {
        let r = request(o);
        let wire = r.encode().unwrap();
        assert_eq!(wire[4..6], (o | 0x100).to_le_bytes());
        assert_eq!(wire[8..16], r.a.to_le_bytes());
        assert_eq!(wire[16..20], r.rights.to_le_bytes());
        assert_eq!(decode_request(&wire), Ok(r));
    }
}

#[test]
fn the_old_numbers_name_no_operation() {
    for o in [op::OPEN, op::READ] {
        // (the old layout, as a program built before the change sends it)
        let mut wire = request(op::STAT).encode().unwrap();
        wire[4..6].copy_from_slice(&o.to_le_bytes());
        let got = decode_request(&wire).unwrap();
        assert_eq!(op::handles(got.op), None);
    }
}

#[test]
fn the_other_operations_keep_their_form() {
    let r = request(op::CLONE);
    let wire = r.encode().unwrap();
    assert_eq!(wire[4..6], op::CLONE.to_le_bytes());
    assert_eq!(wire[8..12], r.rights.to_le_bytes());
    assert_eq!(decode_request(&wire), Ok(r));
}
