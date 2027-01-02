//! DL4 slice B (OD423, OD517): the EXECUTE connection right, the exec form of `GETVMO` and what its Files are charged, and an account with the connection's
//! own rights (`SAME_RIGHTS`). The Files' kernel rights are the daemons' (the suite's `get_vmo_has_execute_by_the_exec_form_and_the_connections_right_alone`).

mod common;

use common::*;
use fileserver::{Transport, EXEC_FILE_COST};
use proto::file::{self, op, rights as pr, status as st};

const DENIED: i32 = -3;
const EXEC: u16 = file::getvmo::EXEC;

/// A connection in an account of its own, with `rights` on the root and room for `files` exec Files; and the account's connection to `/file`.
fn account(f: &mut Fixture, rights: u32, files: u32) -> (u64, u64) {
    let ch = f.channel();
    let held = u64::from(files * EXEC_FILE_COST);
    let r = f
        .call(f.root, op::ACCOUNT, 0, rights, 8, held, b"", Some(ch))
        .unwrap();
    assert_eq!(r.status, 0);
    let root = f.srv.link.last_key;
    let file = f.open(root, "file", 0, rights & !pr::ENUMERATE).unwrap();
    (root, file)
}

fn getvmo(f: &mut Fixture, key: u64, flags: u16) -> Rep {
    f.call(key, op::GETVMO, flags, 0, 0, 0, b"", None).unwrap()
}

#[test]
fn the_exec_form_needs_the_connections_execute_and_takes_no_other_flag() {
    let mut f = Fixture::new();
    let x = f.open(f.root, "file", 0, pr::READ | pr::EXECUTE).unwrap();
    assert_eq!(getvmo(&mut f, x, EXEC).handle, Some(EXEC_HANDLE));
    assert_eq!(getvmo(&mut f, x, 0).handle, Some(VMO_HANDLE));
    // without EXECUTE the exec form is the plain one
    for plain in [f.file_r, f.file_rw] {
        assert_eq!(getvmo(&mut f, plain, EXEC).handle, Some(VMO_HANDLE));
    }
    // EXECUTE alone does not read
    let only = f.open(f.root, "file", 0, pr::EXECUTE).unwrap();
    assert_eq!(getvmo(&mut f, only, EXEC).status, DENIED);
    // a read-only node can be run
    let ro = f.open(f.root, "ro", 0, pr::READ | pr::EXECUTE).unwrap();
    assert_eq!(getvmo(&mut f, ro, EXEC).handle, Some(EXEC_HANDLE));
    assert_eq!(getvmo(&mut f, x, 2).status, st::BAD_REQUEST);
    assert_eq!(getvmo(&mut f, x, EXEC | 2).status, st::BAD_REQUEST);
}

#[test]
fn execute_is_narrowed_like_the_other_rights() {
    let mut f = Fixture::new();
    let ch = f.channel();
    let r = f
        .call(f.root, op::CLONE, 0, pr::READ, 0, 0, b"", Some(ch))
        .unwrap();
    assert_eq!(r.status, 0);
    let narrow = f.srv.link.last_key;
    assert_eq!(
        f.open(narrow, "file", 0, pr::READ | pr::EXECUTE),
        Err(DENIED)
    );
}

#[test]
fn an_exec_file_is_charged_until_it_has_gone() {
    let mut f = Fixture::new();
    let (_, file) = account(&mut f, pr::READ | pr::EXECUTE, 3);
    for _ in 0..3 {
        assert_eq!(getvmo(&mut f, file, EXEC).status, 0);
    }
    assert_eq!(getvmo(&mut f, file, EXEC).status, st::QUOTA);
    // the plain form makes nothing, and is not charged
    assert_eq!(getvmo(&mut f, file, 0).status, 0);
    // one has gone: the refusal finds it
    f.srv.backend.exec_live = 2;
    assert_eq!(getvmo(&mut f, file, EXEC).status, 0);
    assert_eq!(getvmo(&mut f, file, EXEC).status, st::QUOTA);
    // the file is let go: all of it comes back
    f.srv.backend.exec_live = 0;
    let node = f.srv.link.conns[&file].1.node;
    f.srv.backend.let_go.push(node);
    f.srv.sweep_let_go();
    let account = f.srv.link.account_of(file).unwrap();
    assert_eq!(
        f.srv.link.accounts.charge_held(account, 3 * EXEC_FILE_COST),
        Ok(())
    );
}

#[test]
fn an_attempt_that_missed_or_was_refused_keeps_no_charge() {
    let mut f = Fixture::new();
    let (_, file) = account(&mut f, pr::READ | pr::EXECUTE, 1);
    f.srv.backend.miss = true;
    f.srv.backend.miss_wait = 1;
    assert_eq!(f.call(file, op::GETVMO, EXEC, 0, 0, 0, b"", None), None);
    let account = f.srv.link.account_of(file).unwrap();
    assert_eq!(
        f.srv.link.accounts.charge_held(account, EXEC_FILE_COST),
        Ok(())
    );
}

#[test]
fn an_account_with_the_same_rights_has_exactly_the_connections() {
    let mut f = Fixture::new();
    let (root, _) = account(&mut f, pr::READ | pr::ENUMERATE | pr::EXECUTE, 8);
    let same = file::account::SAME_RIGHTS;
    let ch = f.channel();
    let r = f
        .call(
            root,
            op::ACCOUNT,
            same,
            0,
            2,
            u64::from(EXEC_FILE_COST),
            b"",
            Some(ch),
        )
        .unwrap();
    assert_eq!(r.status, 0);
    let made = f.srv.link.last_key;
    let x = f.open(made, "file", 0, pr::READ | pr::EXECUTE).unwrap();
    assert_eq!(getvmo(&mut f, x, EXEC).handle, Some(EXEC_HANDLE));
    assert_eq!(
        f.open(made, "file", 0, pr::WRITE),
        Err(DENIED),
        "no more than it had"
    );
    // it takes no rights of the request's, and no other flag; a connection with none has none to give
    for (flags, rights, want) in [
        (same, pr::READ, st::BAD_REQUEST),
        (2, 0, st::BAD_REQUEST),
        (same | 2, 0, st::BAD_REQUEST),
    ] {
        let ch = f.channel();
        let r = f
            .call(root, op::ACCOUNT, flags, rights, 2, 0, b"", Some(ch))
            .unwrap();
        assert_eq!(r.status, want, "flags {flags} rights {rights}");
    }
    let ch = f.channel();
    let r = f
        .call(f.file_none, op::ACCOUNT, same, 0, 2, 0, b"", Some(ch))
        .unwrap();
    assert_eq!(r.status, DENIED);
}

#[test]
fn a_new_exec_file_returns_what_the_gone_ones_of_the_file_were_charged() {
    let mut f = Fixture::new();
    let rights = pr::READ | pr::EXECUTE;
    let (_, holder) = account(&mut f, rights, 1);
    let (_, gone) = account(&mut f, rights, 1);
    let (_, next) = account(&mut f, rights, 1);
    assert_eq!(getvmo(&mut f, holder, EXEC).status, 0);
    assert_eq!(getvmo(&mut f, gone, EXEC).status, 0);
    // the second's File has gone; the first's is still held
    f.srv.backend.exec_live = 1;
    assert_eq!(getvmo(&mut f, next, EXEC).status, 0);
    let account = f.srv.link.account_of(gone).unwrap();
    assert_eq!(
        f.srv.link.accounts.charge_held(account, EXEC_FILE_COST),
        Ok(())
    );
}

#[test]
fn stale_charges_do_not_refuse_an_account() {
    let mut f = Fixture::new();
    let rights = pr::READ | pr::ENUMERATE | pr::EXECUTE;
    let (root, file) = account(&mut f, rights, 4);
    let mut made = 0;
    while getvmo(&mut f, file, EXEC).status == 0 {
        made += 1;
    }
    assert!(made > 0);
    let open = |f: &mut Fixture| {
        let ch = f.channel();
        f.call(root, op::ACCOUNT, 0, pr::READ, 1, 0, b"", Some(ch))
            .unwrap()
            .status
    };
    assert_eq!(open(&mut f), st::QUOTA, "the account is full of Files");
    f.srv.backend.exec_live = 0;
    assert_eq!(open(&mut f), 0);
}
