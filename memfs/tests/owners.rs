//! memfs owners of file bytes (T294): every file belongs to the owner that made it, whose limit (three quarters of its parent's) and every ancestor's
//! bound the bytes of its files. Written from the rule, not from the code: a write past the limit is `Quota` and changes nothing; another owner is not
//! affected; deleting or shrinking gives the bytes back; an owner nothing holds is gone.

use memfs::{Error, Fs, Limits, ROOT, ROOT_OWNER};

const CHUNK: usize = 64 * 1024;

fn small() -> Fs {
    Fs::new(Limits {
        max_nodes: 1024,
        max_bytes: 1024 * 1024,
        max_file: 1024 * 1024,
        max_meta: 1024 * 1024,
    })
}

/// Make a file as `owner` and fill it chunk by chunk until a write is refused: the bytes it holds.
fn fill(fs: &mut Fs, owner: u32, name: &[u8]) -> (u32, usize, Error) {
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
    let a = fs.owner_open(ROOT_OWNER).unwrap();
    let b = fs.owner_open(ROOT_OWNER).unwrap();
    let (fa, got, e) = fill(&mut fs, a, b"a");
    assert_eq!(e, Error::Quota, "the owner's own limit refuses it");
    assert_eq!(
        got,
        Fs::child_limit(1024 * 1024) / CHUNK * CHUNK,
        "at three quarters of the pool, to the chunk"
    );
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
    let a = fs.owner_open(ROOT_OWNER).unwrap();
    let a1 = fs.owner_open(a).unwrap();
    let (_f, got, e) = fill(&mut fs, a1, b"x");
    assert_eq!(e, Error::Quota);
    assert_eq!(
        got,
        Fs::child_limit(Fs::child_limit(1024 * 1024)) / CHUNK * CHUNK,
        "three quarters of three quarters"
    );
    // the bytes count for each owner above
    assert_eq!(fs.owner_usage(a1).unwrap().0, got);
    assert_eq!(fs.owner_usage(a).unwrap().0, got);
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, got);
    // a sibling of the sub-owner, under the same parent, has what the parent has left
    let a2 = fs.owner_open(a).unwrap();
    let (_g, got2, e2) = fill(&mut fs, a2, b"y");
    assert_eq!(e2, Error::Quota);
    assert_eq!(
        got + got2,
        Fs::child_limit(1024 * 1024) / CHUNK * CHUNK,
        "together they hold what their parent may"
    );
}

#[test]
fn deleting_and_shrinking_give_the_bytes_back() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER).unwrap();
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
    let a = fs.owner_open(ROOT_OWNER).unwrap();
    let b = fs.owner_open(ROOT_OWNER).unwrap();
    fs.set_actor(a);
    let f = fs.create_file(ROOT, b"shared").unwrap();
    fs.set_actor(b);
    fs.write(f, 0, &vec![2u8; CHUNK]).unwrap();
    assert_eq!(fs.owner_usage(a).unwrap().0, CHUNK, "the owner is charged");
    assert_eq!(fs.owner_usage(b).unwrap().0, 0, "the writer is not");
}

#[test]
fn an_owner_nothing_holds_is_gone_and_its_files_hold_it() {
    let mut fs = small();
    let before = fs.owner_count();
    let a = fs.owner_open(ROOT_OWNER).unwrap(); // held once, by whoever opened it
    let a1 = fs.owner_open(a).unwrap();
    assert_eq!(fs.owner_count(), before + 2);
    fs.set_actor(a1);
    let f = fs.create_file(ROOT, b"f").unwrap();
    fs.write(f, 0, b"data").unwrap();
    fs.owner_release(a1);
    fs.owner_release(a);
    assert_eq!(
        fs.owner_count(),
        before + 2,
        "the file keeps its owner, and the owner its parent"
    );
    fs.unlink(ROOT, b"f").unwrap();
    assert_eq!(fs.owner_count(), before, "with the file gone, so are they");
    // an owner id is never reused
    let b = fs.owner_open(ROOT_OWNER).unwrap();
    assert!(b > a1);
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
}

#[test]
fn deleting_the_file_of_an_owner_nothing_else_holds_still_credits_every_owner_above() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER).unwrap();
    let a1 = fs.owner_open(a).unwrap();
    fs.set_actor(a1);
    let f = fs.create_file(ROOT, b"f").unwrap();
    fs.write(f, 0, &vec![3u8; CHUNK]).unwrap();
    fs.owner_release(a1);
    fs.owner_release(a); // the file is all that holds them
    assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, CHUNK);
    fs.unlink(ROOT, b"f").unwrap();
    assert_eq!(
        fs.owner_usage(ROOT_OWNER).unwrap().0,
        0,
        "the root is credited though the owners went with the file"
    );
    assert_eq!(fs.bytes_used(), 0);
}

#[test]
fn a_file_is_charged_the_chunks_it_holds_not_its_length() {
    let mut fs = small();
    let a = fs.owner_open(ROOT_OWNER).unwrap();
    fs.set_actor(a);
    let f = fs.create_file(ROOT, b"f").unwrap();
    fs.write(f, 0, b"x").unwrap();
    assert_eq!(
        fs.owner_usage(a).unwrap().0,
        16 * 1024,
        "one byte holds a chunk"
    );
    assert_eq!(fs.bytes_used(), 16 * 1024);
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
fn the_table_of_owners_is_bounded_and_a_gone_owner_has_no_room() {
    let mut fs = small();
    let mut made = 0;
    loop {
        match fs.owner_open(ROOT_OWNER) {
            Ok(_) => made += 1,
            Err(e) => {
                assert_eq!(e, Error::Quota);
                break;
            }
        }
    }
    assert_eq!(made, memfs::MAX_OWNERS - 1, "the root is one of them");
    // an actor that is gone owns what it makes and has no room to write it
    fs.set_actor(u32::MAX - 7);
    let f = fs.create_file(ROOT, b"f").unwrap();
    assert_eq!(fs.write(f, 0, b"x"), Err(Error::Quota));
}
