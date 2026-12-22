//! STR17: the open path with a refused allocation at each of its points in turn. An open of a file that a backend lends answers a plain status when the server's heap
//! refuses it, the connection and the lender's count are made together or not at all, and the counts are balanced afterwards (what the opens made, `close_conn` gives back).

mod common;
use common::*;
use fileserver::{Lent, Req, Transport};
use proto::file::{op, rights as pr};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

fn encode(op: u16, rights: u32, path: &str) -> Vec<u8> {
    proto::file::Request {
        txid: 3,
        op,
        flags: 0,
        rights,
        a: 0,
        b: 0,
        payload: path.as_bytes(),
    }
    .encode()
    .unwrap()
    .to_vec()
}

fn world() -> Fixture {
    // (with `KALLOC_CHILD=x:1` in the environment an aborting allocation prints its site)
    let _ = failalloc::child_spec();
    let mut b = MemBackend::new();
    b.streams = true;
    Fixture::with(b)
}

/// One `OPEN` (or `CLONE`) of `file` with `rights` with the `n`-th allocation of the handler refused (and all after it, with `persist`); the outcome is checked against the
/// state: a refused open made no connection and no count, and an answered one made the connection and exactly one count at the lender its rights name.
fn run(n: usize, persist: bool, clone: bool, rights: u32) -> (usize, bool) {
    let mut f = world();
    let node = f.srv.link.conn(f.file_rw).unwrap().node;
    let from = if clone { f.file_rw } else { f.root };
    let msg = if clone {
        encode(op::CLONE, rights, "")
    } else {
        encode(op::OPEN, rights, "file")
    };
    let ch = f.channel();
    let before: Vec<u64> = f.srv.link.conns.keys().copied().collect();
    f.srv.link.replies.clear();
    failalloc::start(n);
    failalloc::set_persist(persist);
    failalloc::arm();
    f.srv.request(Req { key: from, rid: 0 }, &msg, Some(ch));
    let made = failalloc::disarm();
    failalloc::set_persist(false);
    failalloc::start(0);
    // (a reply that cannot be built ends the connection of the request, as the server says: the open it answered, if it made one, stays until its client goes)
    assert!(f.srv.link.replies.len() <= 1, "n = {n}");
    let answered = f
        .srv
        .link
        .replies
        .first()
        .map(|r| (proto::file::decode_reply(&r.1).unwrap().status, r.2));
    let fresh: Vec<u64> = f
        .srv
        .link
        .conns
        .keys()
        .copied()
        .filter(|k| !before.contains(k))
        .collect();
    let want = if rights & pr::WRITE != 0 {
        (0, 1)
    } else {
        (1, 0)
    };
    let ok = matches!(answered, Some((0, Some(_))));
    if ok {
        assert_eq!(fresh.len(), 1, "n = {n}");
    }
    match answered {
        Some((0, handle)) => assert!(
            handle.is_some(),
            "an answered open carries the handle, n = {n}"
        ),
        Some((st, handle)) => {
            assert!(
                handle.is_none(),
                "a refused open ({st}) carries no handle, n = {n}"
            );
            assert!(
                fresh.is_empty(),
                "a refused open made no connection, n = {n}"
            );
            assert_eq!(f.srv.backend.lent_counts(node), (0, 0), "no count, n = {n}");
        }
        None => {}
    }
    // each connection made holds exactly one count at the lender its rights name, and nothing else is counted
    let mut counted = (0, 0);
    for k in &fresh {
        match f.srv.link.conn(*k).unwrap().lent {
            Lent::Read => counted.0 += 1,
            Lent::Write => counted.1 += 1,
            Lent::None => {}
        }
    }
    assert_eq!(f.srv.backend.lent_counts(node), counted, "n = {n}");
    if ok {
        assert_eq!(counted, want, "n = {n}");
    }
    // balanced: every lender made is closed once its connections are
    for k in fresh {
        f.srv.close_conn(k);
    }
    assert_eq!(
        f.srv.backend.lenders_made, f.srv.backend.lenders_closed,
        "n = {n}: the lenders made are the lenders closed"
    );
    assert_eq!(f.srv.backend.lent_counts(node), (0, 0), "n = {n}");
    (made, ok)
}

#[test]
fn every_refused_allocation_of_an_open_is_a_plain_status_with_the_counts_balanced() {
    for clone in [false, true] {
        for rights in [pr::READ, pr::READ | pr::WRITE] {
            let mut refused = 0;
            let mut n = 1;
            loop {
                let mut reached = false;
                for persist in [false, true] {
                    let (made, ok) = run(n, persist, clone, rights);
                    reached |= made >= n;
                    refused += usize::from(!ok);
                }
                if !reached {
                    break;
                }
                n += 1;
            }
            assert!(
                refused > 0,
                "some allocation of the open is refusable (clone {clone})"
            );
        }
    }
}
