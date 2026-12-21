//! STR13: the lock operations of the file protocol, through the handler and a model transport: `flock`'s whole-file locks on a file connection, `fcntl`'s range
//! locks on lock owners, the waits that end by a message on the waiter's own channel, and what closing a connection does.

mod common;

use common::{Fixture, VOLUME};
use proto::file::{self, flags as pfl, lock, op, rights as pr, status};

const SH: &[u8] = &[lock::SHARED];
const EX: &[u8] = &[lock::EXCLUSIVE];
const END: u64 = lock::END;

impl Fixture {
    /// A second file connection to `/file`.
    fn another(&mut self, rights: u32) -> u64 {
        self.open(self.root, "file", 0, rights).unwrap()
    }

    /// A lock owner on `key` for process `token`.
    fn owner(&mut self, key: u64, token: u64, pid: u64) -> u64 {
        let ch = self.channel();
        let r = self
            .call(key, op::LOCK_OWNER, 0, 0, token, pid, &[], Some(ch))
            .expect("a reply");
        assert_eq!(r.status, 0, "{r:?}");
        assert!(
            !self.srv.link.closed_handles.contains(&ch),
            "the owner keeps its endpoint"
        );
        self.srv.link.last_key
    }

    /// A lock owner, and the server's end of its channel.
    fn owner_ch(&mut self, key: u64, token: u64, pid: u64) -> (u64, u64) {
        let ch = self.next_channel();
        let o = self.owner(key, token, pid);
        (o, ch)
    }

    fn lock(&mut self, key: u64, kind: &[u8], a: u64, b: u64) -> i32 {
        self.call(key, op::LOCK, 0, 0, a, b, kind, None)
            .expect("a reply")
            .status
    }

    /// A request that may wait: its reply (`a` is the ticket, 0 when it was granted or refused at once) and the waiter's channel.
    fn lock_wait(&mut self, key: u64, kind: &[u8], a: u64, b: u64) -> (common::Rep, u64) {
        let ch = self.channel();
        let r = self
            .call(key, op::LOCK_WAIT, 0, 0, a, b, kind, Some(ch))
            .expect("a reply");
        (r, ch)
    }

    fn unlock(&mut self, key: u64, a: u64, b: u64) -> i32 {
        self.call(key, op::UNLOCK, 0, 0, a, b, &[], None)
            .expect("a reply")
            .status
    }

    fn told(&self) -> Vec<u64> {
        self.srv.link.notified.clone()
    }
}

#[test]
fn a_whole_file_lock_is_of_the_connection_and_a_second_connection_is_refused_or_waits() {
    let mut f = Fixture::new();
    let (a, b) = (f.another(pr::READ | pr::WRITE), f.another(pr::WRITE));
    assert_eq!(f.lock(a, EX, 0, END), 0);
    assert_eq!(f.lock(b, SH, 0, END), status::LOCK_BUSY);
    assert_eq!(f.lock(b, EX, 0, END), status::LOCK_BUSY);
    // a request that waits: a ticket, and the endpoint is kept
    let (r, ch) = f.lock_wait(b, SH, 0, END);
    assert_eq!(r.status, 0);
    assert_ne!(r.a, 0, "a ticket");
    assert!(!f.srv.link.closed_handles.contains(&ch));
    assert_eq!(f.told(), Vec::<u64>::new());
    // the holder lets go: the waiter is written once, and its endpoint closed
    assert_eq!(f.unlock(a, 0, END), 0);
    assert_eq!(f.told(), vec![ch]);
    assert!(f.srv.link.closed_handles.contains(&ch));
    // it holds the lock now
    assert_eq!(f.lock(a, EX, 0, END), status::LOCK_BUSY);
    assert_eq!(f.lock(a, SH, 0, END), 0, "shared with the shared");
    // a lock the connection already has, of the same kind, changes nothing; of the other kind, converts (the old one goes first)
    assert_eq!(f.lock(a, SH, 0, END), 0);
    assert_eq!(f.lock(b, EX, 0, END), status::LOCK_BUSY, "a holds shared");
    assert_eq!(f.unlock(a, 0, END), 0);
    assert_eq!(f.lock(b, EX, 0, END), 0, "b held shared and converts");
    assert_eq!(f.lock(a, SH, 0, END), status::LOCK_BUSY);
}

#[test]
fn closing_a_connection_releases_its_whole_file_lock_and_grants_the_waiter() {
    let mut f = Fixture::new();
    let (a, b) = (
        f.another(pr::READ | pr::WRITE),
        f.another(pr::READ | pr::WRITE),
    );
    assert_eq!(f.lock(a, EX, 0, END), 0);
    let (r, ch) = f.lock_wait(b, EX, 0, END);
    assert_ne!(r.a, 0);
    f.srv.close_conn(a);
    assert_eq!(
        f.told(),
        vec![ch],
        "the last close of the connection ends its lock"
    );
    assert_eq!(
        f.lock(f.file_rw, EX, 0, END),
        status::LOCK_BUSY,
        "b holds it now"
    );
    // closing a waiter's connection drops its request and closes its endpoint
    let c = f.another(pr::READ | pr::WRITE);
    let (r, ch2) = f.lock_wait(c, SH, 0, END);
    assert_ne!(r.a, 0);
    f.srv.close_conn(c);
    assert!(f.srv.link.closed_handles.contains(&ch2));
    assert!(!f.told().contains(&ch2));
}

#[test]
fn a_whole_file_lock_takes_only_the_whole_file_and_only_what_a_file_connection_may() {
    let mut f = Fixture::new();
    let a = f.another(pr::READ | pr::WRITE);
    assert_eq!(
        f.lock(a, EX, 0, 10),
        status::BAD_REQUEST,
        "flock is of the whole file"
    );
    assert_eq!(f.lock(a, EX, 5, 5), status::BAD_REQUEST);
    assert_eq!(f.lock(a, &[0], 0, END), status::BAD_REQUEST, "no kind");
    assert_eq!(f.lock(a, &[3], 0, END), status::BAD_REQUEST);
    assert_eq!(f.lock(a, &[], 0, END), status::BAD_REQUEST);
    // TESTLOCK is for lock owners
    let r = f.call(a, op::TESTLOCK, 0, 0, 0, END, EX, None).unwrap();
    assert_eq!(r.status, status::BAD_REQUEST);
    // a directory is locked like any open file; a connection with no right to read or write has no locks
    assert_eq!(f.lock(f.dir, EX, 0, END), 0);
    assert_eq!(f.unlock(f.dir, 0, END), 0);
    assert_eq!(f.lock(f.file_none, EX, 0, END), pr_denied());
    let ch = f.channel();
    let r = f
        .call(f.file_none, op::LOCK_OWNER, 0, 0, 1, 1, &[], Some(ch))
        .unwrap();
    assert_eq!(r.status, pr_denied());
    assert!(
        f.srv.link.closed_handles.contains(&ch),
        "a refused owner closes its endpoint"
    );
    // unlocking what was never locked is nothing
    assert_eq!(f.unlock(a, 0, END), 0);
    // a lock operation with the wrong number of handles is refused, and its endpoint closed
    let ch = f.channel();
    let r = f.call(a, op::LOCK, 0, 0, 0, END, EX, Some(ch)).unwrap();
    assert_eq!(r.status, status::BAD_REQUEST);
    assert!(f.srv.link.closed_handles.contains(&ch));
    let r = f.call(a, op::LOCK_WAIT, 0, 0, 0, END, EX, None).unwrap();
    assert_eq!(r.status, status::BAD_REQUEST);
}

fn pr_denied() -> i32 {
    abi::status::Status::AccessDenied.code()
}

#[test]
fn a_lock_owner_holds_ranges_and_only_lock_operations_go_through_it() {
    let mut f = Fixture::new();
    let (a, b) = (
        f.another(pr::READ | pr::WRITE),
        f.another(pr::READ | pr::WRITE),
    );
    let (oa, ob) = (f.owner(a, 1, 11), f.owner(b, 2, 22));
    assert_eq!(f.lock(oa, EX, 10, 20), 0);
    assert_eq!(f.lock(ob, EX, 20, 30), 0, "next to it");
    assert_eq!(f.lock(ob, SH, 15, 16), status::LOCK_BUSY);
    assert_eq!(f.lock(oa, SH, 15, 16), 0, "its own range may be changed");
    // the two kinds of lock do not see each other
    assert_eq!(f.lock(a, EX, 0, END), 0);
    assert_eq!(f.lock(b, EX, 0, END), status::LOCK_BUSY);
    assert_eq!(f.lock(ob, EX, 0, 10), 0);
    // TESTLOCK says which range of whom is in the way
    let r = f.call(ob, op::TESTLOCK, 0, 0, 5, 12, EX, None).unwrap();
    assert_eq!(r.status, 0);
    let c = lock::Conflict::decode(r.a, &r.payload)
        .unwrap()
        .expect("a conflict");
    assert_eq!(
        (c.start, c.end, c.kind, c.pid),
        (10, 15, lock::EXCLUSIVE, 11)
    );
    let r = f.call(ob, op::TESTLOCK, 0, 0, 40, 50, EX, None).unwrap();
    assert_eq!((r.status, r.payload.len()), (0, 0));
    // a lock owner is not a way to anything else
    for (o, a, b, p) in [
        (op::STAT, 0, 0, &b""[..]),
        (op::FSTAT, 0, 0, b""),
        (op::READ, 0, 5, b""),
        (op::WRITE, 0, 0, b"x"),
        (op::GETSIZE, 0, 0, b""),
        (op::SYNC, 0, 0, b""),
        (op::GETVMO, 0, 0, b""),
        (op::READDIR, 0, 0, b""),
    ] {
        let r = f.call(oa, o, 0, 0, a, b, p, None).unwrap();
        assert_eq!(r.status, status::BAD_REQUEST, "op {o} on a lock owner");
    }
    let ch = f.channel();
    let r = f.call(oa, op::CLONE, 0, 0, 0, 0, &[], Some(ch)).unwrap();
    assert_eq!(r.status, status::BAD_REQUEST);
    assert!(f.srv.link.closed_handles.contains(&ch));
    let ch = f.channel();
    let r = f
        .call(oa, op::LOCK_OWNER, 0, 0, 3, 3, &[], Some(ch))
        .unwrap();
    assert_eq!(r.status, status::BAD_REQUEST, "no owner of an owner");
    assert!(
        f.srv.link.closed_handles.contains(&ch),
        "its endpoint is closed"
    );
    // unlock cuts a range
    assert_eq!(f.unlock(oa, 12, 14), 0);
    let r = f.call(ob, op::TESTLOCK, 0, 0, 12, 14, EX, None).unwrap();
    assert_eq!(r.payload.len(), 0);
    let r = f.call(ob, op::TESTLOCK, 0, 0, 11, 13, EX, None).unwrap();
    let c = lock::Conflict::decode(r.a, &r.payload).unwrap().unwrap();
    assert_eq!((c.start, c.end), (10, 12));
    // an empty or backwards range is a bad request
    assert_eq!(f.lock(oa, EX, 5, 5), status::BAD_REQUEST);
    assert_eq!(f.lock(oa, EX, 9, 5), status::BAD_REQUEST);
    assert_eq!(f.unlock(oa, 9, 5), status::BAD_REQUEST);
}

#[test]
fn the_death_of_an_owners_holder_releases_its_ranges_and_the_waiter_is_written() {
    let mut f = Fixture::new();
    let (a, b) = (f.another(pr::WRITE), f.another(pr::WRITE));
    let (oa, ob) = (f.owner(a, 1, 11), f.owner(b, 2, 22));
    assert_eq!(f.lock(oa, EX, 0, 100), 0);
    let (r, ch) = f.lock_wait(ob, EX, 50, 60);
    let ticket = r.a;
    assert_ne!(ticket, 0);
    // (the holder's end of the owner channel closes: the transport ends the connection)
    f.srv.close_conn(oa);
    assert_eq!(f.told(), vec![ch]);
    assert_eq!(f.lock(ob, EX, 55, 56), 0, "its own");
    // the file connection that made the owner may go on and close: the owner is the owner's
    f.srv.close_conn(a);
    assert_eq!(f.lock(ob, EX, 55, 56), 0);
    // a cancel after the grant says so; a cancel of a request still waiting ends it
    let r = f
        .call(ob, op::LOCK_CANCEL, 0, 0, ticket, 0, &[], None)
        .unwrap();
    assert_eq!((r.status, r.a), (0, 0));
    let c = f.another(pr::WRITE);
    let oc = f.owner(c, 3, 33);
    let (r, ch2) = f.lock_wait(oc, EX, 55, 56);
    assert_ne!(r.a, 0);
    let r = f
        .call(oc, op::LOCK_CANCEL, 0, 0, r.a, 0, &[], None)
        .unwrap();
    assert_eq!((r.status, r.a), (0, 1));
    assert!(f.srv.link.closed_handles.contains(&ch2));
    assert!(
        !f.told().contains(&ch2),
        "a cancelled wait is closed without a message"
    );
    // (the owner of another owner's request may not cancel it)
    let (r, _) = f.lock_wait(oc, EX, 55, 56);
    let r = f
        .call(ob, op::LOCK_CANCEL, 0, 0, r.a, 0, &[], None)
        .unwrap();
    assert_eq!((r.status, r.a), (0, 0));
}

#[test]
fn a_waiter_that_has_gone_is_not_granted_and_the_next_one_is() {
    let mut f = Fixture::new();
    let a = f.another(pr::READ | pr::WRITE);
    let (b, c) = (
        f.another(pr::READ | pr::WRITE),
        f.another(pr::READ | pr::WRITE),
    );
    let (oa, ob, oc) = (f.owner(a, 1, 1), f.owner(b, 2, 2), f.owner(c, 3, 3));
    assert_eq!(f.lock(oa, EX, 0, 10), 0);
    let (_, gone) = f.lock_wait(ob, EX, 0, 10);
    let (_, next) = f.lock_wait(oc, EX, 0, 10);
    f.srv.link.gone.insert(gone);
    assert_eq!(f.unlock(oa, 0, 10), 0);
    assert_eq!(f.told(), vec![next]);
    assert_eq!(
        f.lock(ob, EX, 0, 10),
        status::LOCK_BUSY,
        "the one that went was not given it"
    );
}

#[test]
fn a_circle_of_three_processes_is_refused_with_deadlock() {
    let mut f = Fixture::new();
    let keys: Vec<u64> = (0..3).map(|_| f.another(pr::WRITE)).collect();
    let o: Vec<u64> = keys
        .iter()
        .enumerate()
        .map(|(i, &k)| f.owner(k, 100 + i as u64, i as u64))
        .collect();
    for i in 0..3u64 {
        assert_eq!(f.lock(o[i as usize], EX, i, i + 1), 0);
    }
    let (r, _) = f.lock_wait(o[0], EX, 1, 2);
    assert_ne!(r.a, 0);
    let (r, _) = f.lock_wait(o[1], EX, 2, 3);
    assert_ne!(r.a, 0);
    let (r, ch) = f.lock_wait(o[2], EX, 0, 1);
    assert_eq!((r.status, r.a), (status::DEADLOCK, 0));
    assert!(
        f.srv.link.closed_handles.contains(&ch),
        "a refused wait closes its endpoint"
    );
    // without the wait it is only busy
    assert_eq!(f.lock(o[2], EX, 0, 1), status::LOCK_BUSY);
    // flock's locks have no circle check: they wait
    let (x, y) = (
        f.another(pr::READ | pr::WRITE),
        f.another(pr::READ | pr::WRITE),
    );
    let z = f.another(pr::READ | pr::WRITE);
    assert_eq!(f.lock(x, EX, 0, END), 0);
    let (r, _) = f.lock_wait(y, EX, 0, END);
    assert_ne!(r.a, 0);
    let (r, _) = f.lock_wait(z, EX, 0, END);
    assert_ne!(r.a, 0);
}

#[test]
fn an_owner_is_held_to_the_limit_and_a_refused_one_is_made_nothing() {
    let mut f = Fixture::new();
    let a = f.another(pr::READ | pr::WRITE);
    let o = f.owner(a, 1, 1);
    for i in 0..lock::OWNER_LIMIT as u64 {
        assert_eq!(f.lock(o, EX, i * 10, i * 10 + 1), 0, "lock {i}");
    }
    assert_eq!(f.lock(o, EX, 100_000, 100_001), status::LOCK_LIMIT);
    // (the refusal made nothing: another owner takes that byte)
    let b = f.another(pr::READ | pr::WRITE);
    let ob = f.owner(b, 2, 2);
    assert_eq!(f.lock(ob, EX, 100_000, 100_001), 0);
    // joining records adds none
    assert_eq!(f.lock(o, EX, 1, 10), 0);
}

#[test]
fn stat_fstat_and_readdir_name_a_file_by_one_id_in_one_volume() {
    let mut f = Fixture::new();
    let ids = |f: &mut Fixture, key: u64, path: &str| -> (u64, u64) {
        let r = f.ok(key, op::STAT, 0, 0, path.as_bytes());
        let s = file::StatInfo::decode(r.a, &r.payload).unwrap();
        (s.ino, s.dev)
    };
    let root = f.root;
    let by_path = ids(&mut f, root, "file");
    let fr = f.ok(f.file_rw, op::FSTAT, 0, 0, &[]);
    let by_fd = file::StatInfo::decode(fr.a, &fr.payload).unwrap();
    assert_eq!(by_path, (by_fd.ino, by_fd.dev));
    assert_eq!(by_path.1, VOLUME);
    assert_ne!(by_path.0, 0);
    let dir = ids(&mut f, root, "dir");
    let inner = ids(&mut f, root, "dir/inner");
    assert_ne!(dir.0, inner.0);
    assert_ne!(dir.0, by_path.0);
    // the listing says the same ids
    let r = f.ok(f.root, op::READDIR, 0, 0, &[]);
    let listed: Vec<(String, u64)> = file::decode_entries(&r.payload)
        .unwrap()
        .map(|e| (String::from_utf8(e.name.to_vec()).unwrap(), e.id))
        .collect();
    assert!(
        listed.contains(&("file".to_string(), by_path.0)),
        "{listed:?}"
    );
    assert!(listed.contains(&("dir".to_string(), dir.0)), "{listed:?}");
    let r = f.ok(f.dir, op::READDIR, 0, 0, &[]);
    let inner_listed = file::decode_entries(&r.payload).unwrap().next().unwrap();
    assert_eq!(inner_listed.id, inner.0);
}

#[test]
fn a_lock_owner_is_a_connection_of_its_account_and_is_refused_when_that_is_full() {
    let mut f = Fixture::new();
    // an account of three connections: its root, a file, and one owner
    let ch = f.channel();
    let root = f.root;
    let r = f
        .call(root, op::ACCOUNT, 0, pr::ALL, 3, 0, &[], Some(ch))
        .unwrap();
    assert_eq!(r.status, 0, "{r:?}");
    let root2 = f.srv.link.last_key;
    let file = f.open(root2, "file", 0, pr::READ).unwrap();
    let _first = f.owner(file, 1, 1);
    let ch = f.channel();
    let r = f
        .call(file, op::LOCK_OWNER, 0, 0, 2, 2, &[], Some(ch))
        .unwrap();
    assert_eq!(r.status, status::QUOTA);
    assert!(f.srv.link.closed_handles.contains(&ch));
    // the refusal made no owner: the file connection still locks as a file
    assert_eq!(f.lock(file, EX, 0, END), 0);
}

#[test]
fn an_unlock_that_would_split_past_the_limit_is_refused_and_changes_nothing() {
    let mut f = Fixture::new();
    let a = f.another(pr::READ | pr::WRITE);
    let o = f.owner(a, 1, 1);
    assert_eq!(f.lock(o, EX, 0, 1_000_000), 0);
    let mut refused = None;
    for i in 0..lock::OWNER_LIMIT as u64 + 2 {
        let st = f.unlock(o, 2 * i + 1, 2 * i + 2);
        if st != 0 {
            refused = Some((i, st));
            break;
        }
    }
    let (i, st) = refused.expect("the limit holds for splits too");
    assert_eq!(st, status::LOCK_LIMIT);
    assert!(i < lock::OWNER_LIMIT as u64);
    // the byte that was refused is still locked: another owner cannot take it
    let b = f.another(pr::READ | pr::WRITE);
    let ob = f.owner(b, 2, 2);
    assert_eq!(f.lock(ob, EX, 2 * i + 1, 2 * i + 2), status::LOCK_BUSY);
}

#[test]
fn every_handle_of_a_lock_request_is_closed_once() {
    let mut f = Fixture::new();
    let (a, b) = (
        f.another(pr::READ | pr::WRITE),
        f.another(pr::READ | pr::WRITE),
    );
    assert_eq!(f.lock(a, EX, 0, END), 0);
    let (_, w1) = f.lock_wait(b, EX, 0, END);
    f.srv.link.gone.insert(w1);
    assert_eq!(f.unlock(a, 0, END), 0);
    let n = f.srv.link.close_log.iter().filter(|&&h| h == w1).count();
    assert_eq!(
        n, 1,
        "a waiter that cannot be told has its endpoint closed once"
    );
}

#[test]
fn a_lock_owner_may_lock_only_what_its_file_connection_could_read_or_write() {
    let mut f = Fixture::new();
    let (r, w) = (f.another(pr::READ), f.another(pr::WRITE));
    let (or, ow) = (f.owner(r, 1, 1), f.owner(w, 2, 2));
    assert_eq!(
        f.lock(or, EX, 0, 10),
        pr_denied(),
        "no write right, no write lock"
    );
    assert_eq!(f.lock(or, SH, 0, 10), 0);
    assert_eq!(
        f.lock(ow, SH, 20, 30),
        pr_denied(),
        "no read right, no read lock"
    );
    assert_eq!(f.lock(ow, EX, 20, 30), 0);
    // a refused wait closes its endpoint, and nothing was queued
    let (rep, ch) = f.lock_wait(or, EX, 40, 50);
    assert_eq!(rep.status, pr_denied());
    assert!(f.srv.link.closed_handles.contains(&ch));
    // flock takes either (it is the connection's, whatever its rights)
    assert_eq!(f.lock(r, EX, 0, END), 0);
}

#[test]
fn lock_rights_adds_a_later_descriptors_rights_to_the_owner_it_proves_it_holds() {
    let mut f = Fixture::new();
    let (r, rw) = (f.another(pr::READ), f.another(pr::READ | pr::WRITE));
    let (o, ch) = f.owner_ch(r, 1, 1);
    assert_eq!(f.lock(o, EX, 0, 10), pr_denied());
    // a handle that is the peer of the owner's channel: the proof
    let proof = f.channel();
    f.srv.link.peers.insert(proof, ch);
    let rep = f
        .call(rw, op::LOCK_RIGHTS, 0, 0, 0, 0, &[], Some(proof))
        .unwrap();
    assert_eq!(rep.status, 0);
    assert!(
        f.srv.link.closed_handles.contains(&proof),
        "the server closes the proof"
    );
    assert_eq!(f.lock(o, EX, 0, 10), 0, "the owner may write-lock now");
    // a handle that is the peer of nothing the server made, or of an owner that has gone, is refused and closed
    let forged = f.channel();
    let rep = f
        .call(rw, op::LOCK_RIGHTS, 0, 0, 0, 0, &[], Some(forged))
        .unwrap();
    assert_eq!(rep.status, status::BAD_REQUEST);
    assert!(f.srv.link.closed_handles.contains(&forged));
    f.srv.close_conn(o);
    let late = f.channel();
    f.srv.link.peers.insert(late, ch);
    let rep = f
        .call(rw, op::LOCK_RIGHTS, 0, 0, 0, 0, &[], Some(late))
        .unwrap();
    assert_eq!(
        rep.status,
        status::BAD_REQUEST,
        "an owner that is gone has no rights to give"
    );
    // an owner does not take it, and it needs an endpoint
    let (o2, ch2) = f.owner_ch(r, 3, 3);
    let p2 = f.channel();
    f.srv.link.peers.insert(p2, ch2);
    let rep = f
        .call(o2, op::LOCK_RIGHTS, 0, 0, 0, 0, &[], Some(p2))
        .unwrap();
    assert_eq!(rep.status, status::BAD_REQUEST);
    assert_eq!(
        f.lock(o2, EX, 0, 1),
        pr_denied(),
        "a refused one added nothing"
    );
    // a connection with no read or write right has nothing to add
    let none = f.channel();
    f.srv.link.peers.insert(none, ch2);
    let rep = f
        .call(f.file_none, op::LOCK_RIGHTS, 0, 0, 0, 0, &[], Some(none))
        .unwrap();
    assert_eq!(rep.status, pr_denied());
    assert_eq!(f.lock(o2, EX, 0, 1), pr_denied());
}

#[test]
fn lock_rights_names_only_an_owner_of_the_same_file_and_the_index_follows_the_owners() {
    let mut f = Fixture::new();
    let (r, rw) = (f.another(pr::READ), f.another(pr::READ | pr::WRITE));
    assert_eq!(f.srv.lock_owner_keys(), 0);
    let (o, ch) = f.owner_ch(r, 1, 1);
    assert_eq!(f.srv.lock_owner_keys(), 1);
    // the same channel end sent twice is one owner: the second is refused and the first keeps its entry
    let dup = f.channel();
    f.srv.link.same_koid.insert(dup, ch);
    let rep = f
        .call(r, op::LOCK_OWNER, 0, 0, 2, 2, &[], Some(dup))
        .unwrap();
    assert_eq!(rep.status, status::BAD_REQUEST);
    assert_eq!(f.srv.lock_owner_keys(), 1);
    // a proof for an owner of another file (the directory's connection has none: a file of the root) is refused
    let other = f
        .open(f.root, "other", pfl::CREATE, pr::READ | pr::WRITE)
        .unwrap();
    let (o2, ch2) = f.owner_ch(other, 3, 3);
    let proof = f.channel();
    f.srv.link.peers.insert(proof, ch2);
    let rep = f
        .call(rw, op::LOCK_RIGHTS, 0, 0, 0, 0, &[], Some(proof))
        .unwrap();
    assert_eq!(rep.status, status::BAD_REQUEST, "an owner of another file");
    assert_eq!(
        f.lock(o2, EX, 0, 1),
        0,
        "its own file connection could write"
    );
    f.srv.close_conn(o);
    f.srv.close_conn(o2);
    assert_eq!(f.srv.lock_owner_keys(), 0, "closed owners leave the index");
}
