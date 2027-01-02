//! STR17: the open path with a refused allocation at each of its points in turn. An open of a file that a backend lends answers a plain status when the server's heap
//! refuses it, the connection and the lender's count are made together or not at all, and the counts are balanced afterwards (what the opens made, `close_conn` gives back).

mod common;
use common::*;
use fileserver::{Lent, Req, Transport};
use proto::file::{op, rights as pr};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

/// What goes wrong after the lender is counted (the allocation sweep reaches the handler's own allocations only: the model's connection table is exempt from it).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Late {
    /// Nothing but the sweep.
    No,
    /// The connection cannot be made: the server's heap (`NoMemory`) or the account's room (`Quota`).
    AddNoMemory,
    AddQuota,
    /// An open with TRUNCATE whose `set_size` fails, after the connection is made.
    SetSize,
}

fn encode(op: u16, flags: u16, rights: u32, path: &str) -> Vec<u8> {
    proto::file::Request {
        txid: 3,
        op,
        flags,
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
fn run(n: usize, persist: bool, clone: bool, rights: u32, late: Late) -> (usize, bool, u32) {
    let mut f = world();
    let node = f.srv.link.conn(f.file_rw).unwrap().node;
    let from = if clone { f.file_rw } else { f.root };
    let flags = if late == Late::SetSize {
        proto::file::flags::TRUNCATE
    } else {
        0
    };
    let msg = if clone {
        encode(op::CLONE, 0, rights, "")
    } else {
        encode(op::OPEN, flags, rights, "file")
    };
    match late {
        Late::AddNoMemory => f.srv.link.add_refusal = Some(svc::Refuse::NoMemory),
        Late::AddQuota => f.srv.link.add_refusal = Some(svc::Refuse::Quota),
        Late::SetSize => f.srv.backend.set_size_refusal = Some(proto::file::status::NO_SPACE),
        Late::No => {}
    }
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
    if late != Late::No {
        // the refusal is the one the test made: a plain status, no handle and no connection, and nothing counted (a TRUNCATE open that fails after its connection ends it)
        assert!(
            matches!(answered, Some((st, None)) if st != 0),
            "{late:?}: a plain status, n = {n}, got {answered:?}"
        );
        assert!(fresh.is_empty(), "{late:?}: no connection, n = {n}");
        assert_eq!(f.srv.backend.lent_counts(node), (0, 0), "{late:?}: n = {n}");
        assert_eq!(
            f.srv.backend.lenders_made, f.srv.backend.lenders_closed,
            "{late:?}: the lenders made are the lenders closed, n = {n}"
        );
        return (made, false, f.srv.backend.lenders_made);
    }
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
    (made, ok, f.srv.backend.lenders_made)
}

#[test]
fn every_refused_allocation_of_an_open_is_a_plain_status_with_the_counts_balanced() {
    let mut refused_after_a_lender = 0;
    for clone in [false, true] {
        for rights in [pr::READ, pr::READ | pr::WRITE] {
            let mut refused = 0;
            let mut n = 1;
            loop {
                let mut reached = false;
                for persist in [false, true] {
                    let (made, ok, lenders) = run(n, persist, clone, rights, Late::No);
                    reached |= made >= n;
                    refused += usize::from(!ok);
                    refused_after_a_lender += usize::from(!ok && lenders > 0);
                }
                if !reached {
                    break;
                }
                n += 1;
            }
            // (a clone walks no path: all it asks of this heap is its reply, which is sent from the stack when there is none, so it is never refused here, unless it makes a
            // writer, which is noted (OD426))
            assert_eq!(
                refused > 0,
                !clone || rights & pr::WRITE != 0,
                "what of an open is refusable (clone {clone})"
            );
        }
    }
    // (after the lender is counted an open asks this heap for its reply alone, which is not a refusal either; `an_open_refused_after_its_lender_was_counted` below
    // is the refusals that can still come there)
    assert_eq!(
        refused_after_a_lender, 0,
        "no open is refused after its lender was counted"
    );
}

/// The connection cannot be made after the backend counted it at a lender (`NoMemory` or `Quota` from the transport), and a truncate that fails after the connection is made:
/// the lender's count is given back in each, for `OPEN` and for `CLONE`, for both lenders.
#[test]
fn an_open_refused_after_its_lender_was_counted_gives_the_count_back() {
    for clone in [false, true] {
        for rights in [pr::READ, pr::READ | pr::WRITE] {
            for late in [Late::AddNoMemory, Late::AddQuota] {
                let (_, ok, lenders) = run(usize::MAX, false, clone, rights, late);
                assert!(!ok && lenders > 0, "{late:?}: a lender was made and let go");
            }
        }
    }
    // (a CLONE names its node and has no path: TRUNCATE applies to an OPEN only)
    let (_, ok, lenders) = run(
        usize::MAX,
        false,
        false,
        pr::READ | pr::WRITE,
        Late::SetSize,
    );
    assert!(!ok && lenders > 0, "a failed truncate gives its count back");
}

/// FA6: a `CREATE` open whose connection is refused for memory leaves no file behind, with whichever allocation of the request refused as well (the undo needs none).
#[test]
fn a_refused_create_open_leaves_no_file() {
    for persist in [false, true] {
        for n in 1..200 {
            let mut f = world();
            f.srv.link.add_refusal = Some(svc::Refuse::NoMemory);
            let msg = encode(op::OPEN, proto::file::flags::CREATE, pr::READ, "new");
            let ch = f.channel();
            f.srv.link.replies.clear();
            failalloc::start(n);
            failalloc::set_persist(persist);
            failalloc::arm();
            f.srv.request(
                Req {
                    key: f.root,
                    rid: 0,
                },
                &msg,
                Some(ch),
            );
            let made = failalloc::disarm();
            failalloc::set_persist(false);
            failalloc::start(0);
            assert!(
                f.srv.backend.fs.lookup(memfs::ROOT, b"new").is_err(),
                "n = {n}, persist = {persist}: the file was left"
            );
            if made < n {
                break;
            }
        }
    }
}

/// A `CREATE | TRUNCATE` open that is refused leaves no file behind: a file just made is empty, and is not truncated.
#[test]
fn a_create_open_with_truncate_leaves_no_file_when_refused() {
    let mut f = world();
    f.srv.backend.set_size_refusal = Some(proto::file::status::NO_SPACE);
    let flags = proto::file::flags::CREATE | proto::file::flags::TRUNCATE;
    let msg = encode(op::OPEN, flags, pr::READ | pr::WRITE, "new");
    let ch = f.channel();
    f.srv.link.replies.clear();
    f.srv.request(
        Req {
            key: f.root,
            rid: 0,
        },
        &msg,
        Some(ch),
    );
    let status = proto::file::decode_reply(&f.srv.link.replies[0].1)
        .unwrap()
        .status;
    let there = f.open(f.root, "new", 0, pr::READ);
    assert_eq!(
        there.is_ok(),
        status == 0,
        "the open answered {status}, and the name is {there:?}"
    );
}
