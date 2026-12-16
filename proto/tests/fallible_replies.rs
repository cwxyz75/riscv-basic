//! QDEF0 / D20: a server that cannot grow refuses with NO_MEMORY and keeps running. Each protocol's `try_encode_reply` builds the reply with
//! a reservation that may be refused (the runtime's is `try_reserve_exact`): a reply that does not fit becomes the header alone with the
//! protocol's no-memory status, and when not even that fits there is no reply (`None`: the server ends the connection, it does not abort).

use proto::{blk, memd, random, reserve_exact};

/// A reservation that grants up to `most` bytes and refuses a larger one, counting the asks.
fn limited(most: usize) -> impl FnMut(&mut Vec<u8>, usize) -> bool {
    move |v, n| n <= most && reserve_exact(v, n)
}

#[test]
fn blk_a_reply_that_does_not_fit_is_a_short_no_memory() {
    let body = vec![7u8; 4096];
    let full = blk::try_encode_reply(5, blk::Status::Ok, &body, &mut limited(usize::MAX)).unwrap();
    assert_eq!(full, blk::encode_reply(5, blk::Status::Ok, &body));
    let short = blk::try_encode_reply(5, blk::Status::Ok, &body, &mut limited(64)).unwrap();
    assert_eq!(short.len(), blk::REPLY_HEADER);
    assert_eq!(short[..4], 5u32.to_le_bytes());
    assert_eq!(
        i32::from_le_bytes(short[4..8].try_into().unwrap()),
        blk::Status::NoMemory as i32
    );
    assert_eq!(blk::Status::from_i32(7), Some(blk::Status::NoMemory));
    assert!(blk::try_encode_reply(5, blk::Status::Ok, &body, &mut limited(0)).is_none());
    // the same server state serves the next request
    assert!(blk::try_encode_reply(6, blk::Status::Ok, &[], &mut limited(usize::MAX)).is_some());
}

#[test]
fn random_a_reply_that_does_not_fit_is_a_short_no_memory() {
    let bytes = vec![1u8; 4096];
    let full =
        random::try_encode_reply(3, random::status::OK, &bytes, &mut limited(usize::MAX)).unwrap();
    assert_eq!(full, random::encode_reply(3, random::status::OK, &bytes));
    let short = random::try_encode_reply(3, random::status::OK, &bytes, &mut limited(64)).unwrap();
    assert_eq!(
        random::decode_reply(&short),
        Some((3, random::status::NO_MEMORY, &[][..]))
    );
    assert!(random::try_encode_reply(3, random::status::OK, &bytes, &mut limited(0)).is_none());
}

#[test]
fn memd_a_reply_that_does_not_fit_is_a_short_no_room() {
    let payload = vec![2u8; 256];
    let full =
        memd::try_encode_reply(9, memd::status::OK, &payload, &mut limited(usize::MAX)).unwrap();
    assert_eq!(full, memd::encode_reply(9, memd::status::OK, &payload));
    let short = memd::try_encode_reply(9, memd::status::OK, &payload, &mut limited(64)).unwrap();
    let r = memd::decode_reply(&short).unwrap();
    assert_eq!(
        (r.txid, r.status, r.payload.len()),
        (9, memd::status::NO_ROOM, 0)
    );
    assert!(memd::try_encode_reply(9, memd::status::OK, &payload, &mut limited(0)).is_none());
}
