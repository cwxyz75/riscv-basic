//! OOM1: a server whose heap is full answers a `STAT` (and a refusal of one): the request's path is split on the stack and the reply is built in
//! the buffer the server keeps ahead, so the answer asks the heap for nothing. The heap here refuses every allocation made while it is armed.

mod common;
use common::*;
use fileserver::Transport;
use proto::file::{op, status as st};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

/// Send a `STAT` of `path` on the root connection with every allocation of the handler failing; the reply's bytes (the model's copy is exempt: `common`).
fn stat_on_a_full_heap(f: &mut Fixture, path: &str) -> proto::file::Reply<'static> {
    let msg = proto::file::Request {
        txid: 7,
        op: op::STAT,
        flags: 0,
        rights: 0,
        a: 0,
        b: 0,
        payload: path.as_bytes(),
    }
    .encode()
    .unwrap();
    f.srv.link.replies.clear();
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    f.srv.request(
        fileserver::Req {
            key: f.root,
            rid: 0,
        },
        &msg,
        None,
    );
    failalloc::disarm();
    failalloc::set_persist(false);
    assert_eq!(f.srv.link.replies.len(), 1, "one reply");
    let bytes = f.srv.link.replies[0].1.clone();
    let r = proto::file::decode_reply(&bytes).unwrap();
    proto::file::Reply {
        txid: r.txid,
        status: r.status,
        a: r.a,
        payload: Box::leak(r.payload.to_vec().into_boxed_slice()),
    }
}

#[test]
fn a_stat_is_answered_with_a_full_heap() {
    for path in ["dir/inner", "file", "dir"] {
        let mut f = Fixture::new();
        let r = stat_on_a_full_heap(&mut f, path);
        assert_eq!(r.txid, 7);
        assert_eq!(r.status, 0, "stat {path}");
        assert_eq!(r.payload.len(), proto::file::STAT_PAYLOAD, "{path}");
    }
}

#[test]
fn a_stat_of_a_missing_name_is_refused_with_a_full_heap() {
    let mut f = Fixture::new();
    let r = stat_on_a_full_heap(&mut f, "dir/nothing");
    assert_eq!(r.status, st::NOT_FOUND);
}

/// Neither the reply nor the buffer kept ahead can be had (the first answer took the buffer, and it could not be made again): the request is still answered, and the
/// connection is kept.
#[test]
fn with_no_buffer_left_a_request_is_still_answered_and_the_connection_kept() {
    let mut f = Fixture::new();
    for n in 0..3 {
        let r = stat_on_a_full_heap(&mut f, "file");
        assert_eq!((r.txid, r.status), (7, 0), "stat {n}");
        let r = stat_on_a_full_heap(&mut f, "dir/nothing");
        assert_eq!((r.txid, r.status), (7, st::NOT_FOUND), "refusal {n}");
    }
    assert!(f.srv.link.conn(f.root).is_some(), "the connection is kept");
}
