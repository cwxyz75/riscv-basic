//! DL4 slice C (OD426): a running program's file is not written, and a file open for writing is not run. The kernel's counts are the model's (`exec_live`,
//! `write_live` and the write lenders' connections); the kernel's own counting is the suite's (`a_running_programs_file_refuses_a_writer` and the others).

mod common;

use common::*;
use fileserver::Transport;
use proto::file::{self, flags, op, rights as pr, status as st};

const EXEC: u16 = file::getvmo::EXEC;

fn getvmo(f: &mut Fixture, key: u64, flags: u16) -> Rep {
    f.call(key, op::GETVMO, flags, 0, 0, 0, b"", None).unwrap()
}

fn fixture() -> Fixture {
    let mut f = Fixture::new();
    f.srv.backend.streams = true;
    f
}

fn size(f: &Fixture, key: u64) -> u64 {
    let node = f.srv.link.conns[&key].1.node;
    f.srv.backend.fs.size(node).unwrap()
}

#[test]
fn a_running_file_is_not_opened_for_writing_or_cut() {
    let mut f = fixture();
    let r = f.open(f.root, "file", 0, pr::READ).unwrap();
    // a connection to the node itself (chmod): no data handle, so it is no writer
    let node_only = open_node(&mut f, "file");
    let before = size(&f, r);
    f.srv.backend.exec_live = 1;
    assert_eq!(
        f.open(f.root, "file", 0, pr::READ | pr::WRITE),
        Err(st::TEXT_BUSY)
    );
    assert_eq!(
        f.open(f.root, "file", 0, pr::WRITE | pr::READ),
        Err(st::TEXT_BUSY)
    );
    assert_eq!(
        f.open(f.root, "file", flags::TRUNCATE, pr::READ | pr::WRITE),
        Err(st::TEXT_BUSY)
    );
    let cut = f
        .call(node_only, op::SETSIZE, 0, 0, 0, 0, b"", None)
        .unwrap();
    assert_eq!(cut.status, st::TEXT_BUSY);
    assert_eq!(size(&f, r), before, "nothing was cut");
    assert_eq!(
        f.srv.backend.lent_counts(f.srv.link.conns[&r].1.node),
        (1, 0)
    );
    // reading it is not refused
    assert!(f.open(f.root, "file", 0, pr::READ).is_ok());
    f.srv.backend.exec_live = 0;
    assert!(f.open(f.root, "file", 0, pr::READ | pr::WRITE).is_ok());
}

#[test]
fn an_open_of_the_node_itself_is_no_writer_and_is_not_refused() {
    let mut f = fixture();
    f.srv.backend.exec_live = 1;
    let n = open_node(&mut f, "file");
    let node = f.srv.link.conns[&n].1.node;
    assert_eq!(f.srv.backend.lent_counts(node), (0, 0));
    // with TRUNCATE it would cut the file
    assert_eq!(
        open_node_flags(&mut f, "file", flags::TRUNCATE).unwrap_err(),
        st::TEXT_BUSY
    );
}

#[test]
fn a_file_open_for_writing_is_not_run() {
    let mut f = fixture();
    let x = f.open(f.root, "file", 0, pr::READ | pr::EXECUTE).unwrap();
    let w = f.open(f.root, "file", 0, pr::READ | pr::WRITE).unwrap();
    assert_eq!(getvmo(&mut f, x, EXEC).status, st::TEXT_BUSY);
    assert_eq!(
        getvmo(&mut f, x, 0).status,
        0,
        "the plain form is not refused"
    );
    // the writing connection itself
    let wx = f
        .open(f.root, "file", 0, pr::READ | pr::WRITE | pr::EXECUTE)
        .unwrap();
    assert_eq!(getvmo(&mut f, wx, EXEC).status, st::TEXT_BUSY);
    f.srv.link.close_conn(wx);
    f.srv.link.close_conn(w);
    f.srv.release_closed();
    assert_eq!(getvmo(&mut f, x, EXEC).handle, Some(EXEC_HANDLE));
    // a stream or a mapping that outlived its connection
    f.srv.backend.write_live = 1;
    assert_eq!(getvmo(&mut f, x, EXEC).status, st::TEXT_BUSY);
}

#[test]
fn a_writer_whose_close_is_not_yet_taken_does_not_refuse() {
    let mut f = fixture();
    let x = f.open(f.root, "file", 0, pr::READ | pr::EXECUTE).unwrap();
    let a = f.open(f.root, "file", 0, pr::READ | pr::WRITE).unwrap();
    let b = f.open(f.root, "file", 0, pr::READ | pr::WRITE).unwrap();
    // one was taken and not handed back yet, one's close is still in the port
    f.srv.link.close_conn(a);
    f.srv.link.dead.insert(b);
    assert_eq!(getvmo(&mut f, x, EXEC).handle, Some(EXEC_HANDLE));
    assert!(f.srv.link.conn(b).is_none());
    // a writer still there among dead ones refuses
    f.srv.backend.exec_live = 0;
    let dead = f.open(f.root, "file", 0, pr::READ | pr::WRITE).unwrap();
    let live = f.open(f.root, "file", 0, pr::READ | pr::WRITE).unwrap();
    f.srv.link.dead.insert(dead);
    assert_eq!(getvmo(&mut f, x, EXEC).status, st::TEXT_BUSY);
    assert!(f.srv.link.conn(dead).is_none() && f.srv.link.conn(live).is_some());
}

#[test]
fn a_running_file_is_replaced_by_rename_and_removed() {
    let mut f = fixture();
    let r = f.open(f.root, "file", 0, pr::READ).unwrap();
    let old = f.srv.link.conns[&r].1.node;
    let new = f
        .open(f.root, "new", flags::CREATE, pr::READ | pr::WRITE)
        .unwrap();
    f.srv.link.close_conn(new);
    f.srv.release_closed();
    f.srv.backend.exec_live = 1;
    let rn = rename(&mut f, "new", "file");
    assert_eq!(rn, 0);
    assert_ne!(f.srv.backend.fs.lookup(memfs::ROOT, b"file").unwrap(), old);
    let u = f
        .call(f.root, op::UNLINK, 0, 0, 0, 0, b"file", None)
        .unwrap();
    assert_eq!(u.status, 0);
}

fn open_node_flags(f: &mut Fixture, path: &str, fl: u16) -> Result<u64, i32> {
    let ch = f.channel();
    let b = file::OPEN_NODE;
    let r = f
        .call(
            f.root,
            op::OPEN,
            fl,
            pr::READ | pr::WRITE,
            0,
            b,
            path.as_bytes(),
            Some(ch),
        )
        .unwrap();
    if r.status != 0 {
        return Err(r.status);
    }
    assert_eq!(r.handle, None, "no data handle");
    Ok(f.srv.link.last_key)
}

fn open_node(f: &mut Fixture, path: &str) -> u64 {
    open_node_flags(f, path, 0).unwrap()
}

fn rename(f: &mut Fixture, from: &str, to: &str) -> i32 {
    let both = format!("{from}{to}");
    f.call(
        f.root,
        op::RENAME,
        0,
        0,
        from.len() as u64,
        0,
        both.as_bytes(),
        None,
    )
    .unwrap()
    .status
}
