//! memfs owners of file bytes (T294, OD197): every file belongs to the owner that made it (and passes to the nearest living owner above when it is gone, OD198), whose own limit (the `c` of its Account request; 0 is none
//! of its own) and every ancestor's bound the bytes of its files. Written from the rule, not from the code: a write past the limit is `Quota` and changes nothing; another owner is not
//! affected; deleting or shrinking gives the bytes back; an owner nothing holds is gone.

#[path = "common/owned.rs"]
mod owned;
use memfs::{Error, Fs, Limits, OwnerId, ROOT, ROOT_OWNER};
use owned::Owned;

const CHUNK: usize = 64 * 1024;

const POOL: usize = 1024 * 1024;
const CAP: usize = 768 * 1024;

fn small() -> Fs {
    let mut fs = Fs::new(Limits {
        max_nodes: 1024,
        max_bytes: POOL,
        max_file: POOL,
        max_meta: 1024 * 1024,
    })
    .unwrap();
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
    assert_eq!(fs.read_v(f, 0, 10), Ok(b"data".to_vec()));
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
    })
    .unwrap();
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

// ---------------------------------------------------------------------------------------------------------- grants (STR9)

mod grants {
    use super::*;
    use memfs::{CHUNK as REAL_CHUNK, PAGE};

    fn page(n: usize) -> usize {
        n.div_ceil(PAGE) * PAGE
    }

    /// A kernel's view of a file: what is in it (the content size) and the limit its writers have.
    #[derive(Clone, Copy, Default)]
    struct K {
        content: usize,
        limit: usize,
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// A write of `n` bytes at the end of the file, as the kernel and a pager do it: past the limit the pager is asked, and a refusal is the write's.
    fn write(fs: &mut Fs, id: u32, k: &mut K, n: usize) -> Result<(), Error> {
        let end = k.content + n;
        while end > k.limit {
            let mut tried = 0;
            let g = loop {
                match fs.grant(id, k.limit as u64, (end - k.limit) as u64) {
                    Ok(g) => break g,
                    Err(Error::Quota) if tried < 64 => {
                        // a refused file has a neighbour's spare taken, and asks again
                        let Some(v) = fs.spare_victim(id) else {
                            return Err(Error::Quota);
                        };
                        tried += 1;
                        revoke(fs, v, None);
                    }
                    Err(e) => return Err(e),
                }
            };
            k.limit = g;
            if end > g {
                // (a grant as far as the room goes: what fits is written, and the writer asks again for the rest)
                k.content = k.content.max(g);
                fs.observe(id, k.content);
            }
        }
        k.content = end;
        fs.observe(id, end);
        Ok(())
    }

    thread_local! {
        static KS: std::cell::RefCell<std::collections::BTreeMap<u32, K>> = Default::default();
    }

    /// The revoke of a file's unused grant: the kernel's limit goes down to its content, rounded to a page.
    fn revoke(fs: &mut Fs, id: u32, own: Option<&mut K>) {
        let new = KS.with(|m| {
            let mut m = m.borrow_mut();
            let k = m.get_mut(&id).expect("a file the model made");
            k.limit = page(k.content);
            k.limit
        });
        if let Some(own) = own {
            own.limit = new;
        }
        fs.set_grant(id, new);
    }

    fn check(fs: &Fs, files: &[(u32, OwnerId)], what: &str) {
        let mut total = std::collections::BTreeMap::<OwnerId, usize>::new();
        for &(id, owner) in files {
            let (len, grant) = fs.file_extent(id).unwrap();
            let k = KS.with(|m| m.borrow()[&id]);
            assert!(
                k.limit <= grant.max(len),
                "{what}: the kernel's limit is inside the tree's grant"
            );
            assert!(
                k.content <= k.limit.max(len),
                "{what}: content within the limit"
            );
            *total.entry(owner).or_default() += len.max(grant).div_ceil(REAL_CHUNK) * REAL_CHUNK;
        }
        let (root_used, root_limit) = fs.owner_usage(ROOT_OWNER).unwrap();
        assert!(
            root_used <= root_limit,
            "{what}: the root's usage {root_used} passes its limit {root_limit}"
        );
        assert_eq!(
            root_used,
            total.values().sum::<usize>(),
            "{what}: usage is what the files are charged"
        );
        for (&o, &t) in &total {
            let (used, limit) = fs.owner_usage(o).unwrap();
            assert!(used <= limit, "{what}: owner {o} passes its limit");
            assert!(
                used >= t,
                "{what}: an owner pays at least for its own files"
            );
        }
        assert!(
            fs.bytes_used() <= fs.limits().max_bytes,
            "{what}: the byte pool"
        );
    }

    /// An account's grants and usage never pass its limit, over random files, writes and revokes; what the account is charged for is exactly the files'.
    #[test]
    fn an_accounts_grants_and_usage_never_pass_its_limit() {
        for seed in 1..=40u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut fs = small();
            let a = fs.owner_open(ROOT_OWNER, 20 * REAL_CHUNK).unwrap();
            let b = fs.owner_open(a, 8 * REAL_CHUNK).unwrap();
            let owners = [a, b];
            KS.with(|m| m.borrow_mut().clear());
            let mut files: Vec<(u32, OwnerId)> = Vec::new();
            for step in 0..400 {
                match rng.below(10) {
                    0 | 1 if files.len() < 12 => {
                        let o = owners[rng.below(2)];
                        fs.set_actor(o);
                        let id = fs.create_file(ROOT, format!("f{step}").as_bytes()).unwrap();
                        fs.retain(id).unwrap();
                        KS.with(|m| m.borrow_mut().insert(id, K::default()));
                        files.push((id, o));
                    }
                    2 | 3 if !files.is_empty() => {
                        let (id, _) = files[rng.below(files.len())];
                        revoke(&mut fs, id, None);
                    }
                    _ if !files.is_empty() => {
                        let (id, _) = files[rng.below(files.len())];
                        let mut k = KS.with(|m| m.borrow()[&id]);
                        let n = 1 + rng.below(3 * REAL_CHUNK);
                        let r = write(&mut fs, id, &mut k, n);
                        if r.is_ok() {
                            KS.with(|m| m.borrow_mut().insert(id, k));
                        } else {
                            assert_eq!(r, Err(Error::Quota));
                        }
                    }
                    _ => {}
                }
                check(&fs, &files, &format!("seed {seed} step {step}"));
            }
            // every revoke leaves each file charged for what it holds, rounded to a chunk
            for &(id, _) in &files {
                revoke(&mut fs, id, None);
            }
            check(&fs, &files, "after the last revoke");
            for &(id, _) in &files {
                let (len, grant) = fs.file_extent(id).unwrap();
                assert!(grant <= page(len), "no spare remains after a revoke");
            }
        }
    }

    /// A file that is refused for want of room is served after a neighbour's spare grant is taken, and not before.
    #[test]
    fn a_refused_file_is_served_after_a_neighbours_spare_is_taken() {
        let mut fs = small();
        let a = fs.owner_open(ROOT_OWNER, 10 * REAL_CHUNK).unwrap();
        fs.set_actor(a);
        let (f, g) = (
            fs.create_file(ROOT, b"f").unwrap(),
            fs.create_file(ROOT, b"g").unwrap(),
        );
        KS.with(|m| {
            m.borrow_mut().clear();
            m.borrow_mut().insert(f, K::default());
            m.borrow_mut().insert(g, K::default());
        });
        let mut kf = K::default();
        // f writes a byte: the grant steps up (a chunk is the least, and the step is the size doubled, up to a MiB): it holds more than it uses
        write(&mut fs, f, &mut kf, 4 * REAL_CHUNK).unwrap();
        write(&mut fs, f, &mut kf, 1).unwrap();
        KS.with(|m| m.borrow_mut().insert(f, kf));
        let (len, grant) = fs.file_extent(f).unwrap();
        assert_eq!(len, 4 * REAL_CHUNK + 1);
        assert_eq!(grant, 8 * REAL_CHUNK, "the step doubled the file");
        // g asks for the rest of the account's room and more: refused alone...
        let mut kg = K::default();
        let big = 5 * REAL_CHUNK;
        let part = fs.grant(g, 0, big as u64).unwrap();
        assert!(part < big, "f's spare is held against g: only what is free");
        assert_eq!(
            fs.grant(g, part as u64, 4096),
            Err(Error::Quota),
            "and then nothing"
        );
        // ...and served once f's spare is taken
        write(&mut fs, g, &mut kg, big).unwrap();
        KS.with(|m| m.borrow_mut().insert(g, kg));
        let (len, grant) = fs.file_extent(f).unwrap();
        assert_eq!(
            (len, grant),
            (4 * REAL_CHUNK + 1, 4 * REAL_CHUNK + PAGE),
            "f keeps what it holds, to a page"
        );
        assert_eq!(fs.owner_usage(a).unwrap().0, 10 * REAL_CHUNK);
    }

    /// The figures of the old WRITE: a file's writes stop exactly at the account's last chunk, a grant is never refused short of it.
    #[test]
    fn writes_stop_at_the_accounts_bytes_to_the_chunk() {
        let mut fs = small();
        let a = fs.owner_open(ROOT_OWNER, 10 * REAL_CHUNK).unwrap();
        fs.set_actor(a);
        let id = fs.create_file(ROOT, b"f").unwrap();
        KS.with(|m| {
            m.borrow_mut().clear();
            m.borrow_mut().insert(id, K::default());
        });
        let mut k = K::default();
        let mut total = 0;
        loop {
            match write(&mut fs, id, &mut k, 4096) {
                Ok(()) => total += 4096,
                Err(e) => {
                    assert_eq!(e, Error::Quota);
                    break;
                }
            }
        }
        assert_eq!(
            total,
            10 * REAL_CHUNK,
            "exact to the chunk, whatever the steps were"
        );
    }

    /// A request for more than the account has left is granted as far as the account goes, to the chunk; the next request is refused.
    #[test]
    fn a_request_past_the_room_is_granted_what_fits() {
        let mut fs = small();
        let a = fs.owner_open(ROOT_OWNER, 10 * REAL_CHUNK).unwrap();
        fs.set_actor(a);
        let id = fs.create_file(ROOT, b"f").unwrap();
        let got = fs.grant(id, 0, 30 * REAL_CHUNK as u64).unwrap();
        assert_eq!(got, 10 * REAL_CHUNK, "all the account has");
        assert_eq!(
            fs.grant(id, got as u64, 4096),
            Err(Error::Quota),
            "and no more"
        );
    }

    /// The lenders a file's server has made (STR17) are charged to the file's account until its next NO_HOLDERS (`set_hold_cost`), a refusal changes nothing, and what is charged is
    /// given back with the node.
    #[test]
    fn the_lenders_of_a_file_are_charged_to_its_account() {
        let mut fs = small();
        let a = fs.owner_open(ROOT_OWNER, 4 * REAL_CHUNK).unwrap();
        fs.set_actor(a);
        let f = fs.create_file(ROOT, b"f").unwrap();
        fs.set_hold_cost(f, 1000).unwrap();
        assert_eq!(fs.owner_usage(a).unwrap().0, 1000);
        assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, 1000, "and above it");
        assert_eq!(
            fs.set_hold_cost(f, 5 * REAL_CHUNK),
            Err(Error::Quota),
            "no room: refused"
        );
        assert_eq!(fs.owner_usage(a).unwrap().0, 1000, "nothing changed");
        fs.set_hold_cost(f, 400).unwrap();
        assert_eq!(fs.owner_usage(a).unwrap().0, 400, "fewer holders: less");
        // the room it takes is the file's bytes' room
        let mut k = K::default();
        KS.with(|m| m.borrow_mut().insert(f, K::default()));
        write(&mut fs, f, &mut k, 4 * REAL_CHUNK).unwrap_err();
        fs.set_hold_cost(f, 0).unwrap();
        fs.unlink(ROOT, b"f").unwrap();
        fs.set_hold_cost(f, 0).unwrap_err();
        assert_eq!(fs.owner_usage(a).unwrap().0, 0);
        // a node that dies with holders still counted gives them back
        let g = fs.create_file(ROOT, b"g").unwrap();
        fs.retain(g).unwrap();
        fs.set_hold_cost(g, 700).unwrap();
        fs.unlink(ROOT, b"g").unwrap();
        assert_eq!(fs.owner_usage(a).unwrap().0, 700, "held by a connection");
        fs.release(g);
        assert_eq!(fs.owner_usage(a).unwrap().0, 0);
    }

    /// A file the limits of the tree say is too big is `TooBig`, not `Quota`, and nothing changes.
    #[test]
    fn a_grant_past_the_largest_file_is_too_big() {
        let mut fs = Fs::new(Limits {
            max_nodes: 16,
            max_bytes: POOL,
            max_file: 5 * REAL_CHUNK,
            max_meta: 1024 * 1024,
        })
        .unwrap();
        let f = fs.create_file(ROOT, b"f").unwrap();
        assert_eq!(
            fs.grant(f, 0, 5 * REAL_CHUNK as u64 + 1),
            Err(Error::TooBig)
        );
        assert_eq!(fs.grant(f, 0, u64::MAX), Err(Error::TooBig));
        assert_eq!(fs.file_extent(f), Some((0, 0)));
        // a step is cut at the largest file
        assert_eq!(
            fs.grant(f, 0, 4 * REAL_CHUNK as u64 + 1),
            Ok(5 * REAL_CHUNK)
        );
    }
}
