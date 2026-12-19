//! memfs owners of file bytes (T294, OD197): every file belongs to the owner that made it (and passes to the nearest living owner above when it is gone, OD198), whose own limit (the `c` of its Account request; 0 is none
//! of its own) and every ancestor's bound the bytes of its files. Written from the rule, not from the code: a write past the limit is `Quota` and changes nothing; another owner is not
//! affected; deleting or shrinking gives the bytes back; an owner nothing holds is gone.

use memfs::{Error, Fs, Limits, OwnerId, ROOT, ROOT_OWNER};

const CHUNK: usize = 64 * 1024;

const POOL: usize = 1024 * 1024;
const CAP: usize = 768 * 1024;

fn small() -> Fs {
    let mut fs = Fs::new(Limits {
        max_nodes: 1024,
        max_bytes: POOL,
        max_file: POOL,
        max_meta: 1024 * 1024,
    });
    fs.set_held_limit(POOL);
    fs
}

/// Make a file as `owner` and fill it chunk by chunk until a write is refused: the bytes it holds.
fn fill(fs: &mut Fs, owner: OwnerId, name: &[u8]) -> (u32, usize, Error) {
    fs.set_actor(owner);
    let f = fs.create_file(ROOT, name).unwrap();
    let buf = vec![7u8; CHUNK];
    let mut at = 0usize;
    loop {
        match fs.write(f, at as u64, &buf) {
            Ok(n) => at += n,
            Err(e) => return (f, at, e),
        }
    }
}

#[test]
fn an_owner_stops_at_its_limit_and_another_can_still_write() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER, CAP).unwrap();
    let b = fs.owner_open(ROOT_OWNER, 0).unwrap();
    let (fa, got, e) = fill(&mut fs, a, b"a");
    assert_eq!(e, Error::Quota, "the owner's own limit refuses it");
    assert_eq!(got, CAP, "at its own cap, to the chunk");
    assert_eq!(fs.bytes_used(), got, "nothing past the limit was written");
    assert!(
        fs.bytes_used() < fs.limits().max_bytes,
        "the pool itself still has room"
    );
    // the other owner writes
    let (_fb, got_b, _e) = fill(&mut fs, b, b"b");
    assert!(got_b >= CHUNK, "the second owner wrote {got_b} bytes");
    // and the first owner's refused write left its file as it was
    assert_eq!(fs.size(fa).unwrap() as usize, got);
}

#[test]
fn sub_owners_are_bound_by_every_owner_above_them() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER, CAP).unwrap();
    let a1 = fs.owner_open(a, 0).unwrap();
    let (_f, got, e) = fill(&mut fs, a1, b"x");
    assert_eq!(e, Error::Quota);
    assert_eq!(got, CAP, "no limit of its own: its parent's");
    // the bytes count for each owner above
    assert_eq!(fs.owner_usage(a1).unwrap().0, got);
    assert_eq!(fs.owner_usage(a).unwrap().0, got);
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, got);
    // a sibling of the sub-owner, under the same parent, has what the parent has left
    let a2 = fs.owner_open(a, 0).unwrap();
    let (_g, got2, e2) = fill(&mut fs, a2, b"y");
    assert_eq!(e2, Error::Quota);
    assert_eq!(got2, 0, "the parent's room is spent");
    // and a child with a cap of its own stops there, with its parent still able to write
    fs.set_size(_f, 0).unwrap();
    let a3 = fs.owner_open(a, 128 * 1024).unwrap();
    let (_h, got3, e3) = fill(&mut fs, a3, b"z");
    assert_eq!(e3, Error::Quota);
    assert_eq!(got3, 128 * 1024, "a child stops at its cap");
    let (_p, got_p, _e) = fill(&mut fs, a, b"parent");
    assert_eq!(got_p, CAP - got3, "the parent has the rest of its own");
}

#[test]
fn deleting_and_shrinking_give_the_bytes_back() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER, CAP).unwrap();
    let (f, got, _e) = fill(&mut fs, a, b"f");
    assert_eq!(fs.owner_usage(a).unwrap().0, got);
    fs.set_size(f, (got / 2) as u64).unwrap();
    assert_eq!(
        fs.owner_usage(a).unwrap().0,
        got / 2,
        "a shrink is credited"
    );
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, got / 2);
    fs.set_actor(a);
    fs.write(f, (got / 2) as u64, &vec![1u8; CHUNK]).unwrap();
    fs.retain(f).unwrap(); // (a connection holds it)
    fs.unlink(ROOT, b"f").unwrap();
    assert_eq!(
        fs.owner_usage(a).unwrap().0,
        got / 2 + CHUNK,
        "a file still open is still charged"
    );
    fs.release(f);
    assert_eq!(
        fs.owner_usage(a).unwrap().0,
        0,
        "a deleted file is credited"
    );
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 0);
}

#[test]
fn the_owner_of_a_file_pays_whoever_writes_it() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER, 0).unwrap();
    let b = fs.owner_open(ROOT_OWNER, 0).unwrap();
    fs.set_actor(a);
    let f = fs.create_file(ROOT, b"shared").unwrap();
    fs.set_actor(b);
    fs.write(f, 0, &vec![2u8; CHUNK]).unwrap();
    assert_eq!(fs.owner_usage(a).unwrap().0, CHUNK, "the owner is charged");
    assert_eq!(fs.owner_usage(b).unwrap().0, 0, "the writer is not");
}

#[test]
fn an_owner_nothing_living_holds_is_gone_and_its_files_pass_up() {
    let mut fs = small();
    let before = fs.owner_count();
    let a = fs.owner_open(ROOT_OWNER, 0).unwrap(); // held once, by whoever opened it
    let a1 = fs.owner_open(a, 0).unwrap();
    assert_eq!(fs.owner_count(), before + 2);
    fs.set_actor(a1);
    let f = fs.create_file(ROOT, b"f").unwrap();
    fs.write(f, 0, b"data").unwrap();
    fs.owner_release(a1);
    assert_eq!(fs.owner_count(), before + 1, "the child is gone at once");
    fs.owner_release(a);
    assert_eq!(
        fs.owner_count(),
        before,
        "and so is its parent, with the file still there"
    );
    assert_eq!(fs.read(f, 0, 10), Ok(b"data".to_vec()));
    // the file is the root's now, and its charge is still on the root
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 16 * 1024);
    // an owner id is never reused
    let b = fs.owner_open(ROOT_OWNER, 0).unwrap();
    assert!(b > a1);
}

/// OD198: a file made by an account that has gone is the nearest living account's: it can grow, charged there, and is never stuck with the
/// dead account's own limit.
#[test]
fn a_file_of_a_dead_owner_passes_to_the_nearest_living_one_and_can_grow() {
    let mut fs = small();
    let starter = fs.owner_open(ROOT_OWNER, CAP).unwrap();
    let prog = fs.owner_open(starter, 64 * 1024).unwrap();
    fs.set_actor(prog);
    let f = fs.create_file(ROOT, b"db").unwrap();
    assert_eq!(fs.write(f, 0, &vec![1u8; 64 * 1024]), Ok(64 * 1024));
    assert_eq!(
        fs.write(f, 64 * 1024, b"x"),
        Err(Error::Quota),
        "the program is at its limit"
    );
    assert_eq!(fs.owner_usage(starter).unwrap().0, 64 * 1024);
    // the program ends
    fs.owner_release(prog);
    assert_eq!(fs.owner_usage(prog), None, "the program's owner is gone");
    // exactly once: the starter counts the file as its own now, the root as before
    assert_eq!(fs.owner_usage(starter).unwrap().0, 64 * 1024);
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 64 * 1024);
    // a second program (or the starter) can extend it, charged to the starter, past the dead program's limit
    let prog2 = fs.owner_open(starter, 256 * 1024).unwrap();
    fs.set_actor(prog2);
    assert_eq!(
        fs.write(f, 64 * 1024, &vec![2u8; 128 * 1024]),
        Ok(128 * 1024)
    );
    assert_eq!(fs.owner_usage(starter).unwrap().0, 192 * 1024);
    assert_eq!(
        fs.owner_usage(prog2).unwrap().0,
        0,
        "the file is not the second program's"
    );
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 192 * 1024);
    // the starter's own limit still applies to it
    let rest = fs.write(f, 192 * 1024, &vec![3u8; CAP]);
    assert_eq!(rest, Err(Error::Quota));
    // deleting credits the starter and the root exactly once
    fs.unlink(ROOT, b"db").unwrap();
    assert_eq!(fs.owner_usage(starter).unwrap().0, 0);
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 0);
    assert_eq!(fs.bytes_used(), 0);
}

#[test]
fn files_pass_over_every_dead_owner_to_the_nearest_living_one() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER, 0).unwrap();
    let b = fs.owner_open(a, 0).unwrap();
    let c = fs.owner_open(b, 0).unwrap();
    fs.set_actor(c);
    let f = fs.create_file(ROOT, b"f").unwrap();
    fs.write(f, 0, b"x").unwrap();
    fs.set_actor(b);
    let g = fs.create_file(ROOT, b"g").unwrap();
    fs.write(g, 0, b"y").unwrap();
    // `b` has no connection of its own once its opener lets go, but `c` is under it: it stays living, and holds the limit `c` is charged to
    fs.owner_release(b);
    assert!(
        fs.owner_usage(b).is_some(),
        "a living child keeps its parent"
    );
    // `c` goes: both `c` and `b` have nothing living: the files go to `a`, which a connection still holds
    fs.owner_release(c);
    assert_eq!(fs.owner_usage(b), None);
    assert_eq!(fs.owner_usage(c), None);
    assert_eq!(fs.owner_usage(a).unwrap().0, 32 * 1024, "both files, once");
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 32 * 1024);
    fs.set_actor(a);
    let h = fs.create_file(ROOT, b"h").unwrap();
    assert_eq!(fs.write(f, 1, b"z"), Ok(1), "still writable");
    assert_eq!(fs.write(h, 0, b"w"), Ok(1));
    assert_eq!(fs.owner_usage(a).unwrap().0, 48 * 1024);
    // when `a` goes too they pass to the root, which is never gone
    fs.owner_release(a);
    assert_eq!(fs.owner_usage(a), None);
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 48 * 1024);
    fs.unlink(ROOT, b"f").unwrap();
    fs.unlink(ROOT, b"g").unwrap();
    fs.unlink(ROOT, b"h").unwrap();
    assert_eq!(
        fs.owner_usage(ROOT_OWNER).unwrap().0,
        0,
        "nothing lost up the chain"
    );
    assert_eq!(fs.owner_count(), 1);
}

#[test]
fn a_dead_childs_cap_does_not_outlive_it_and_its_parents_does() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER, 128 * 1024).unwrap();
    let a1 = fs.owner_open(a, 0).unwrap();
    fs.set_actor(a1);
    let f = fs.create_file(ROOT, b"f").unwrap();
    fs.write(f, 0, &vec![1u8; 96 * 1024]).unwrap();
    fs.owner_release(a1);
    // the file is a's: growing it past a's cap is refused
    assert_eq!(
        fs.write(f, 96 * 1024, &vec![1u8; 64 * 1024]),
        Err(Error::Quota)
    );
    assert_eq!(fs.write(f, 96 * 1024, &vec![1u8; 32 * 1024]), Ok(32 * 1024));
}

#[test]
fn the_pool_is_still_the_server_wide_limit() {
    let mut fs = small();
    fs.set_actor(ROOT_OWNER);
    let f = fs.create_file(ROOT, b"big").unwrap();
    let buf = vec![3u8; CHUNK];
    let mut at = 0;
    while fs.write(f, at, &buf).is_ok() {
        at += CHUNK as u64;
    }
    assert_eq!(
        at as usize,
        1024 * 1024,
        "the root owner may use the whole pool"
    );
    assert!(fs.write(f, at, b"x").is_err());
}

#[test]
fn a_file_is_charged_the_chunks_it_holds_not_its_length() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER, CAP).unwrap();
    fs.set_actor(a);
    let f = fs.create_file(ROOT, b"f").unwrap();
    fs.write(f, 0, b"x").unwrap();
    assert_eq!(
        fs.owner_usage(a).unwrap().0,
        16 * 1024,
        "one byte holds a chunk"
    );
    assert_eq!(fs.bytes_used(), 1, "the pool's limit counts lengths");
    // the owner's 768 KiB is 48 chunks: 48 one-byte files, and the 49th is refused
    let mut made = 1;
    loop {
        let n = format!("f{made}");
        let g = fs.create_file(ROOT, n.as_bytes()).unwrap();
        match fs.write(g, 0, b"x") {
            Ok(_) => made += 1,
            Err(e) => {
                assert_eq!(e, Error::Quota);
                break;
            }
        }
    }
    assert_eq!(
        made, 48,
        "tiny files cannot hold more than their chunks cost"
    );
}

#[test]
fn an_owner_with_no_limit_of_its_own_can_fill_its_parents_room_shared_with_the_parent() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER, CAP).unwrap();
    let a1 = fs.owner_open(a, 0).unwrap();
    // the parent writes first
    let (_p, got_p, e) = fill(&mut fs, a, b"p");
    assert_eq!((got_p, e), (CAP, Error::Quota));
    let (_c, got_c, _e) = fill(&mut fs, a1, b"c");
    assert_eq!(got_c, 0, "the room is shared, and the parent used it");
    fs.unlink(ROOT, b"p").unwrap();
    let (_c, got_c, _e) = fill(&mut fs, a1, b"c2");
    assert_eq!(got_c, CAP, "freed, the child can have all of it");
    // directly under the root with no limit: the pool
    let b = fs.owner_open(ROOT_OWNER, 0).unwrap();
    fs.unlink(ROOT, b"c2").unwrap();
    let (_f, got_b, _e) = fill(&mut fs, b, b"b");
    assert_eq!(got_b, POOL);
}

#[test]
fn the_table_of_owners_has_no_count_of_its_own_and_a_gone_owner_has_no_room() {
    // (IOL7: more owners than the node limit, and than the old table's `max_nodes + 1024`)
    let mut fs = Fs::new(Limits {
        max_nodes: 100,
        ..Limits::default()
    });
    for _ in 0..2000 {
        fs.owner_open(ROOT_OWNER, 0).expect("an owner is made");
    }
    assert_eq!(fs.owner_count(), 2001, "the root is one of them");
    // an actor that is gone owns what it makes and has no room to write it
    fs.set_actor(u64::from(u32::MAX) - 7);
    let f = fs.create_file(ROOT, b"f").unwrap();
    assert_eq!(fs.write(f, 0, b"x"), Err(Error::Quota));
}

#[test]
fn releases_of_owners_that_are_gone_or_still_held_change_nothing() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER, CAP).unwrap();
    fs.owner_hold(a); // a second connection
    fs.set_actor(a);
    let f = fs.create_file(ROOT, b"f").unwrap();
    fs.write(f, 0, b"x").unwrap();
    fs.owner_release(a);
    assert!(fs.owner_usage(a).is_some(), "one connection still holds it");
    // an owner with no connection of its own, kept by a child, stays and is still a parent
    let b = fs.owner_open(a, 0).unwrap();
    fs.owner_release(a);
    assert!(fs.owner_usage(a).is_some(), "its child keeps it");
    fs.owner_release(a); // (too many: nothing happens, the child is still there)
    assert!(fs.owner_usage(a).is_some());
    let b2 = fs.owner_open(b, 0).unwrap();
    assert_eq!(fs.owner_usage(b2).unwrap().0, 0);
    fs.owner_release(b2);
    fs.owner_release(b);
    assert_eq!(fs.owner_usage(a), None, "all of them gone");
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 16 * 1024);
    // owners that are gone, and the root, are released without harm
    fs.owner_release(a);
    fs.owner_release(ROOT_OWNER);
    fs.owner_release(12345);
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 16 * 1024);
    // a create by an actor that has gone is the root's... of no one: it holds nothing and has no room
    let g = fs.create_file(ROOT, b"g").unwrap();
    assert_eq!(fs.write(g, 0, b"y"), Err(Error::Quota));
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 16 * 1024);
}
