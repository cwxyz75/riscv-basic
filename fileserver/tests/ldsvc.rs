//! DL1 slice 1E: the loader service a file server serves over one of its directories (`Server::add_loader`): the exec form of the files in it, and nothing
//! else of the tree.

mod common;

use common::*;
use fileserver::Transport;
use proto::file::{op, rights as pr};
use proto::ldsvc::{decode_reply, status, Reply, Request};

/// A fixture with `/lib` (a library, and a subdirectory) and a loader connection on it; and the connection's key and `/lib`'s node.
fn loader() -> (Fixture, u64, u32) {
    let mut b = MemBackend::new();
    b.kept_files = true;
    let lib = b.fs.mkdir(memfs::ROOT, b"lib").unwrap();
    let so = b.fs.create_file(lib, b"libm.so").unwrap();
    b.fs.write(so, 0, b"the library").unwrap();
    b.fs.mkdir(lib, b"sub").unwrap();
    let mut f = Fixture::with(b);
    let ch = f.channel();
    let key = f.srv.add_loader(svc::ROOT, ch, lib, ()).unwrap();
    (f, key, lib)
}

fn ask(f: &mut Fixture, key: u64, r: Request<'_>, handle: Option<u64>) -> (Reply, Option<u64>) {
    let mut msg = FVec::new();
    r.encode_into(&mut msg, 3).unwrap();
    raw(f, key, &msg, handle, r)
}

fn raw(
    f: &mut Fixture,
    key: u64,
    msg: &[u8],
    handle: Option<u64>,
    asked: Request<'_>,
) -> (Reply, Option<u64>) {
    f.srv.link.replies.clear();
    f.srv.request(fileserver::Req { key, rid: 0 }, msg, handle);
    let (_, bytes, h) = f.srv.link.replies.pop().expect("answered at once");
    let r = decode_reply(&bytes, 3, asked, usize::from(h.is_some())).expect("a reply");
    (r, h)
}

#[test]
fn a_library_of_the_directory_is_served_in_its_exec_form() {
    let (mut f, key, _) = loader();
    let (r, h) = ask(&mut f, key, Request::Load(b"libm.so"), None);
    assert_eq!(
        (r.status, r.offset, r.len, h),
        (status::OK, 0, 11, Some(EXEC_HANDLE))
    );
}

#[test]
fn only_a_file_of_that_directory_is_served() {
    let (mut f, key, _) = loader();
    // `file` is the root's, not `/lib`'s
    for name in [&b"file"[..], b"libz.so", b"sub"] {
        let (r, h) = ask(&mut f, key, Request::Load(name), None);
        assert_eq!((r.status, h), (status::NOT_FOUND, None), "{name:?}");
    }
    // a path is not a name
    let msg = [&[3, 0, 0, 0, 1, 0, 0, 0][..], b"../file"].concat();
    let (r, _) = raw(&mut f, key, &msg, None, Request::Load(b"x"));
    assert_eq!(r.status, status::BAD_REQUEST);
}

#[test]
fn nothing_is_made_for_a_load() {
    // a file whose exec form would be a File of its own (one of `/tmp`'s) is not served: no account would be charged for it
    let (mut f, key, _) = loader();
    f.srv.backend.kept_files = false;
    let (r, h) = ask(&mut f, key, Request::Load(b"libm.so"), None);
    assert_eq!((r.status, h), (status::NOT_FOUND, None));
    assert_eq!(f.srv.backend.exec_live, 0);
}

#[test]
fn the_loader_connection_is_no_file_connection() {
    let (mut f, key, _) = loader();
    let mut msg = proto::file::Request {
        txid: 3,
        op: op::STAT,
        flags: 0,
        rights: pr::ALL,
        a: 0,
        b: 0,
        payload: b"libm.so",
    }
    .encode()
    .unwrap();
    // as it is, it is no request of this protocol
    let whole = msg.to_vec();
    f.srv.link.replies.clear();
    f.srv.request(fileserver::Req { key, rid: 0 }, &whole, None);
    for (_, bytes, h) in f.srv.link.replies.drain(..) {
        assert_eq!((bytes.len(), h), (proto::ldsvc::REPLY_LEN, None));
        assert_ne!(bytes[4..8], [0; 4], "refused");
    }
    // (with the reserved bytes cleared the header is a `Load` of a name no library has, or nothing at all: never a STAT)
    msg[6..8].fill(0);
    f.srv.link.replies.clear();
    f.srv.request(fileserver::Req { key, rid: 0 }, &msg, None);
    let (_, bytes, h) = f.srv.link.replies.pop().expect("answered");
    assert_eq!((bytes.len(), h), (proto::ldsvc::REPLY_LEN, None));
    assert_ne!(bytes[4..8], [0; 4], "refused");
}

#[test]
fn a_clone_past_the_accounts_limit_is_refused_and_its_end_closed() {
    let (mut f, _, lib) = loader();
    let limits = svc::Limits {
        conns: 2,
        ..svc::Limits::NONE
    };
    let account = f.srv.link.open_account(svc::ROOT, limits).unwrap();
    let ch = f.channel();
    let key = f.srv.add_loader(account, ch, lib, ()).unwrap();
    let second = f.channel();
    assert_eq!(
        ask(&mut f, key, Request::Clone, Some(second)).0.status,
        status::OK
    );
    let (conns, third) = (f.srv.link.conns.len(), f.channel());
    let (r, h) = ask(&mut f, key, Request::Clone, Some(third));
    assert_eq!((r.status, h), (status::NO_MEMORY, None));
    assert_eq!(f.srv.link.conns.len(), conns);
    assert!(f.srv.link.closed_handles.contains(&third));
}

#[test]
fn a_clone_is_served_the_same_and_costs_nothing_once_closed() {
    let (mut f, key, _) = loader();
    let conns = f.srv.link.conns.len();
    let ch = f.channel();
    let (r, h) = ask(&mut f, key, Request::Clone, Some(ch));
    assert_eq!((r.status, h), (status::OK, None));
    let second = f.srv.link.last_key;
    assert_ne!(second, key);
    assert_eq!(f.srv.link.conns.len(), conns + 1);
    assert_eq!(
        ask(&mut f, second, Request::Load(b"libm.so"), None)
            .0
            .status,
        status::OK
    );
    // a clone of the clone
    let ch3 = f.channel();
    assert_eq!(ask(&mut f, second, Request::Clone, Some(ch3)).0.status, 0);
    let third = f.srv.link.last_key;
    for k in [third, second] {
        f.srv.close_conn(k);
    }
    assert_eq!(f.srv.link.conns.len(), conns);
    assert_eq!(
        ask(&mut f, key, Request::Load(b"libm.so"), None).0.status,
        status::OK
    );
    assert_eq!(f.srv.link.account_of(key), Some(svc::ROOT));
}

#[test]
fn a_clone_that_cannot_be_served_is_refused_and_its_end_closed() {
    let (mut f, key, _) = loader();
    let (r, _) = ask(&mut f, key, Request::Clone, Some(BAD_CHANNEL));
    assert_ne!(r.status, status::OK);
    assert!(f.srv.link.closed_handles.contains(&BAD_CHANNEL));
    f.srv.link.add_refusal = Some(svc::Refuse::NoMemory);
    let ch = f.channel();
    assert_eq!(
        ask(&mut f, key, Request::Clone, Some(ch)).0.status,
        status::NO_MEMORY
    );
    assert!(f.srv.link.closed_handles.contains(&ch));
    // a handle nobody asked for is closed
    let msg = {
        let mut m = FVec::new();
        Request::Load(b"libm.so").encode_into(&mut m, 3).unwrap();
        m
    };
    let ch = f.channel();
    let (r, _) = raw(&mut f, key, &msg, Some(ch), Request::Load(b"libm.so"));
    assert_eq!(r.status, status::BAD_REQUEST);
    assert!(f.srv.link.closed_handles.contains(&ch));
}
