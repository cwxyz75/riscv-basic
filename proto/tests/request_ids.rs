//! The request-id classification of every protocol (T296, OD189, OD193): each module's `REQUESTS` table is consistent, a request's key
//! says whether it needs an id exactly when the table does, and a retry is the same request with one bit set that the server clears
//! before the decoder runs.

use proto::retry::{self, Retry};
use proto::{blk, clock, console, devmgr, file, launch, memd, net, random, spawn};

type Table = (&'static str, &'static [(&'static str, u16, Retry)]);

fn tables() -> Vec<Table> {
    vec![
        ("file", file::REQUESTS),
        ("net", net::REQUESTS),
        ("blk", blk::REQUESTS),
        ("devmgr", devmgr::REQUESTS),
        ("launch", launch::REQUESTS),
        ("spawn", spawn::REQUESTS),
        ("console", console::REQUESTS),
        ("console::term", console::term::REQUESTS),
        ("clock", clock::REQUESTS),
        ("random", random::REQUESTS),
        ("memd", memd::REQUESTS),
    ]
}

#[test]
fn every_table_is_consistent() {
    for (module, table) in tables() {
        assert!(!table.is_empty(), "{module}");
        for (i, (name, op, _)) in table.iter().enumerate() {
            assert!(
                *op < retry::RETRY,
                "{name}: the retry bit is bit 15 of the operation"
            );
            assert!(
                name.starts_with(module),
                "{name} is in the table of {module}"
            );
            for (other, other_op, _) in &table[i + 1..] {
                assert_ne!(op, other_op, "{name} and {other} share an operation");
                assert_ne!(name, other);
            }
        }
    }
}

/// A request message of `op` as every protocol begins one: `txid u32, op u16`, then `rest`.
fn msg(txid: u32, op: u16, rest: &[u8]) -> Vec<u8> {
    let mut m = txid.to_le_bytes().to_vec();
    m.extend_from_slice(&op.to_le_bytes());
    m.extend_from_slice(rest);
    m
}

#[test]
fn a_key_tracks_exactly_the_requests_that_need_an_id() {
    type KeyFn = fn(&[u8]) -> Option<retry::Key>;
    let keyed: [(&str, KeyFn); 8] = [
        ("file", file::request_key),
        ("net", net::request_key),
        ("devmgr", devmgr::request_key),
        ("launch", launch::request_key),
        ("spawn", spawn::request_key),
        ("console", console::request_key),
        ("console::term", console::term::request_key),
        ("memd", memd::request_key),
    ];
    for (module, key_of) in keyed {
        let table = tables().into_iter().find(|t| t.0 == module).unwrap().1;
        for (name, op, class) in table {
            let m = msg(77, *op, &[0; 40]);
            let k = key_of(&m).unwrap_or_else(|| panic!("{name} has no key"));
            assert_eq!(k.id, 77, "{name}");
            assert!(!k.retry, "{name}");
            assert_eq!(k.track, *class == Retry::Id, "{name}");
            // the retry: the same bytes with bit 15 of the operation set, the same id and hash
            let again = retry::marked(&m);
            let kr = key_of(&again).unwrap();
            assert!(kr.retry, "{name}");
            assert_eq!((kr.id, kr.fp, kr.track), (k.id, k.fp, k.track), "{name}");
            let mut cleared = again.clone();
            retry::clear(&mut cleared);
            assert_eq!(cleared, m, "{name}");
        }
        // an operation the protocol does not have has no key, marked or not
        let unknown = msg(1, 0x7ffe, &[0; 8]);
        assert_eq!(key_of(&unknown), None, "{module}");
        assert_eq!(key_of(&retry::marked(&unknown)), None, "{module}");
        assert_eq!(key_of(&[1, 2, 3]), None, "{module}");
    }
}

#[test]
fn a_cleared_retry_decodes_as_the_request_it_repeats() {
    let first = file::Request {
        txid: 9,
        op: file::op::MKDIR,
        flags: 0,
        rights: 0,
        a: 0,
        b: 0,
        payload: b"dir",
    }
    .encode()
    .unwrap();
    let mut again = retry::marked(&first);
    // a decoder that does not know the mark refuses it (a server without the table answers BAD_REQUEST) ...
    assert_ne!(
        file::decode_request(&again).map(|r| r.op),
        Ok(file::op::MKDIR)
    );
    // ... and the runtime clears it first
    retry::clear(&mut again);
    assert_eq!(file::decode_request(&again), file::decode_request(&first));

    let spawn_req = spawn::encode_signal(4, 77, 15);
    let mut again = retry::marked(&spawn_req);
    assert!(spawn::decode_message(&again).is_err());
    retry::clear(&mut again);
    assert_eq!(
        spawn::decode_message(&again),
        spawn::decode_message(&spawn_req)
    );
}

#[test]
fn a_different_request_has_a_different_hash() {
    let a = file::Request {
        txid: 9,
        op: file::op::WRITE,
        flags: 0,
        rights: 0,
        a: 0,
        b: 0,
        payload: b"one",
    };
    let b = file::Request {
        a: 4096,
        ..a.clone()
    };
    let c = file::Request {
        payload: b"three",
        ..a.clone()
    };
    let key = |r: &file::Request| file::request_key(&r.encode().unwrap()).unwrap();
    assert_ne!(key(&a).fp, key(&b).fp, "the offset");
    assert_ne!(key(&a).fp, key(&c).fp, "the length");
    assert_eq!(key(&a), key(&a.clone()));
}
