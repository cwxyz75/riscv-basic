//! QDEF0 / D20: a server that cannot grow refuses with NO_MEMORY and keeps running. Each protocol's `try_encode_reply` builds the reply with
//! a reservation that may be refused (the runtime's is `try_reserve_exact`): a reply that does not fit becomes the header alone with the
//! protocol's no-memory status, and when not even that fits there is no reply (`None`: the server ends the connection, it does not abort).

use proto::{blk, memd, random, reserve_exact};

/// A reservation that grants up to `most` bytes and refuses a larger one.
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

#[test]
fn the_array_replies_are_the_vector_replies() {
    assert_eq!(
        proto::clock::reply_bytes(3, 0, 99, 2).to_vec(),
        proto::clock::encode_reply(3, 0, 99, 2)
    );
    assert_eq!(
        proto::devmgr::reply_bytes(4, proto::devmgr::Status::NoMemory).to_vec(),
        proto::devmgr::encode_reply(4, proto::devmgr::Status::NoMemory)
    );
    assert_eq!(
        proto::launch::reply_bytes(5, -3).to_vec(),
        proto::launch::encode_reply(5, -3)
    );
    assert_eq!(
        proto::console::reply_bytes(6, 1).to_vec(),
        proto::console::encode_reply(6, 1)
    );
    assert_eq!(
        proto::console::reply_value_bytes(7, 0, 9).to_vec(),
        proto::console::encode_reply_value(7, 0, 9)
    );
    let info = blk::Info {
        sectors: 77,
        sector_size: 512,
        read_only: true,
        max_io: 8,
    };
    assert_eq!(blk::info_bytes(&info).to_vec(), blk::encode_info(&info));
}

#[test]
fn a_listing_built_entry_by_entry_is_the_encoded_page_and_fails_cleanly() {
    use proto::file::{encode_entries, push_entry, DirEntry};
    use std::collections::BTreeMap;
    let pids: BTreeMap<u32, ()> = (1..=300u32)
        .filter(|p| p % 3 != 0)
        .map(|p| (p, ()))
        .collect();
    for cookie in [&b""[..], b"50", b"meminfo", b"nonsense", b"99999"] {
        for page in [64usize, 1000, 4096] {
            let p = proto::procfs::root_page(&pids, cookie, page / 4);
            let (want, n) = encode_entries(&p.entries, page);
            let (got, m) =
                proto::procfs::try_root_listing(&pids, cookie, page, &mut reserve_exact).unwrap();
            assert_eq!((got, m), (want, n), "cookie {cookie:?} page {page}");
        }
    }
    // a refused reservation is None, not a short page
    assert!(proto::procfs::try_root_listing(&pids, b"", 4096, &mut limited(0)).is_none());
    // one entry at a time: it stops at the byte bound, and reports a refusal
    let mut out = Vec::new();
    assert_eq!(
        push_entry(&mut out, 8, false, false, b"abcd", &mut reserve_exact),
        Some(true)
    );
    assert_eq!(
        push_entry(&mut out, 8, false, false, b"abcd", &mut reserve_exact),
        Some(false)
    );
    assert_eq!(
        push_entry(&mut Vec::new(), 100, true, false, b"x", &mut limited(0)),
        None
    );
    let _ = DirEntry {
        is_dir: false,
        is_link: false,
        name: Vec::new(),
    };
    // the fixed lists resume as `entries_after` does
    let names: [&[u8]; 3] = [b"status", b"stat", b"cmdline"];
    for cookie in [&b""[..], b"stat", b"cmdline", b"7", b"zzz", b"status"] {
        let all: Vec<DirEntry> = names
            .iter()
            .map(|n| DirEntry {
                is_dir: false,
                is_link: false,
                name: n.to_vec(),
            })
            .collect();
        let want = proto::file::entries_after(all, cookie).len();
        let got = proto::procfs::static_from(&names, cookie).map_or(0, |i| names.len() - i);
        assert_eq!(got, want, "cookie {cookie:?}");
    }
}
