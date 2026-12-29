//! IOL7: memfs's ceilings are tmpfs's (half of RAM, no node count of its own), the owner table grows and an owner knows its files, `query` is
//! a range of an index set with a work budget, and a heap refusal is `NoMemory`. The step counts are taken at two sizes: the work follows what is
//! asked for, not what the tree holds.

#[path = "common/owned.rs"]
mod owned;
use memfs::{
    AttrType, Error, Fs, Limits, NodeId, Store, StoreError, Term, QUERY_BUDGET, ROOT, ROOT_OWNER,
};
use owned::{Owned, OwnedTerm};

fn big() -> Limits {
    Limits {
        max_nodes: 1 << 20,
        max_bytes: 1 << 30,
        max_file: 1 << 30,
        max_meta: 1 << 30,
    }
}

#[test]
fn limits_for_ram_are_tmpfs_defaults() {
    // 1 GiB of RAM: 512 MiB of data, a file may be all of it, 131,072 nodes
    let l = Limits::for_ram(262_144);
    assert_eq!(l.max_bytes, 512 << 20);
    assert_eq!(l.max_file, 512 << 20);
    assert_eq!(l.max_nodes, 131_072);
    assert_eq!(l.max_meta, 512 << 20);
    // 256 MiB (the test machine): 128 MiB and 32,768 nodes
    let l = Limits::for_ram(65_536);
    assert_eq!((l.max_bytes, l.max_nodes), (128 << 20, 32_768));
}

/// A store whose memory is gone: everything that allocates says so.
struct Dry;
impl Store for Dry {
    type File = ();
    fn new_file(&mut self) {}
    fn read(&self, _: &(), _: usize, _: usize, _: usize) -> Option<falloc::FVec<u8>> {
        None
    }
    fn write(&mut self, _: &mut (), _: usize, _: usize, _: &[u8]) -> Result<(), StoreError> {
        Err(StoreError::NoMemory)
    }
    fn resize(&mut self, _: &mut (), _: usize, _: usize) -> Result<(), StoreError> {
        Err(StoreError::NoMemory)
    }
    fn discard(&mut self, _: (), _: usize) {}
    fn capacity(&self, _: &()) -> usize {
        0
    }
}

#[test]
fn a_refusal_of_memory_is_no_memory_not_quota() {
    let mut fs = Fs::with_store(Limits::default(), Dry).unwrap();
    let f = fs.create_file(ROOT, b"f").unwrap();
    assert_eq!(fs.write(f, 0, b"x"), Err(Error::NoMemory));
    assert_eq!(fs.set_size(f, 10), Err(Error::NoMemory));
    // and a figure of `Limits` stays `Quota`
    let mut fs = Fs::new(Limits {
        max_nodes: 2,
        ..Limits::default()
    })
    .unwrap();
    fs.create_file(ROOT, b"a").unwrap();
    assert_eq!(fs.create_file(ROOT, b"b"), Err(Error::Quota));
}

/// `n` files in the root owned by the root owner, then an account that owns one file.
fn root_files_and_one_account(n: usize) -> (Fs, memfs::OwnerId, NodeId) {
    let mut fs = Fs::new(big()).unwrap();
    for i in 0..n {
        fs.create_file(ROOT, format!("f{i}").as_bytes()).unwrap();
    }
    let acct = fs.owner_open(ROOT_OWNER, 0).unwrap();
    fs.set_actor(acct);
    let mine = fs.create_file(ROOT, b"mine").unwrap();
    fs.write(mine, 0, b"data").unwrap();
    fs.set_actor(ROOT_OWNER);
    (fs, acct, mine)
}

#[test]
fn releasing_an_owner_visits_only_its_own_files() {
    let mut visited = Vec::new();
    for n in [1_000, 100_000] {
        let (mut fs, acct, mine) = root_files_and_one_account(n);
        let (_, held) = (0, fs.owner_usage(ROOT_OWNER).unwrap().0);
        let before = fs.steps();
        fs.owner_release(acct);
        visited.push(fs.steps() - before);
        assert_eq!(fs.owner_count(), 1, "the account is gone");
        // the file is the heir's now: its bytes are charged there and a later owner release finds it by the heir's list
        assert_eq!(fs.owner_usage(ROOT_OWNER).unwrap().0, held);
        fs.set_actor(ROOT_OWNER);
        fs.unlink(ROOT, b"mine").unwrap();
        assert_eq!(
            fs.owner_usage(ROOT_OWNER).unwrap().0,
            0,
            "{mine} was credited to the heir"
        );
    }
    assert_eq!(visited, [1, 1], "one node at either size");
}

#[test]
fn an_owner_chain_dies_into_the_heir_with_every_file() {
    let mut fs = Fs::new(big()).unwrap();
    let a = fs.owner_open(ROOT_OWNER, 0).unwrap();
    let b = fs.owner_open(a, 0).unwrap();
    let mut ids = Vec::new();
    for (who, name) in [(a, "a1"), (b, "b1"), (b, "b2"), (a, "a2")] {
        fs.set_actor(who);
        ids.push(fs.create_file(ROOT, name.as_bytes()).unwrap());
    }
    fs.set_actor(ROOT_OWNER);
    let root_file = fs.create_file(ROOT, b"r").unwrap();
    fs.owner_release(b); // `a` is still held by its connection
    assert_eq!(fs.owner_count(), 2);
    fs.owner_release(a);
    assert_eq!(fs.owner_count(), 1);
    // all five are the root owner's: unlinking each, and the heir's list is whole, so a later account still finds its own only
    let c = fs.owner_open(ROOT_OWNER, 0).unwrap();
    fs.set_actor(c);
    let cf = fs.create_file(ROOT, b"c1").unwrap();
    fs.set_actor(ROOT_OWNER);
    let before = fs.steps();
    fs.owner_release(c);
    assert_eq!(fs.steps() - before, 1);
    for id in ids.into_iter().chain([root_file, cf]) {
        assert!(fs.size(id).is_ok());
    }
    for n in ["a1", "b1", "b2", "a2", "r", "c1"] {
        fs.unlink(ROOT, n.as_bytes()).unwrap();
    }
    assert_eq!(fs.node_count(), 1);
}

/// `n` files in the root, `tagged` of them with an indexed attribute inside `dir`, and `outside` more outside it.
fn tagged_tree(n_plain: usize, tagged_below: usize, tagged_outside: usize) -> (Fs, NodeId) {
    let mut fs = Fs::new(big()).unwrap();
    fs.make_index(b"tag", AttrType::U64).unwrap();
    let dir = fs.mkdir(ROOT, b"dir").unwrap();
    let other = fs.mkdir(ROOT, b"other").unwrap();
    for i in 0..n_plain {
        fs.create_file(ROOT, format!("p{i}").as_bytes()).unwrap();
    }
    for i in 0..tagged_below {
        let f = fs.create_file(dir, format!("t{i}").as_bytes()).unwrap();
        fs.attr_set(f, b"tag", AttrType::U64, &7u64.to_le_bytes())
            .unwrap();
    }
    for i in 0..tagged_outside {
        let f = fs.create_file(other, format!("o{i}").as_bytes()).unwrap();
        fs.attr_set(f, b"tag", AttrType::U64, &7u64.to_le_bytes())
            .unwrap();
    }
    (fs, dir)
}

#[test]
fn a_query_visits_what_matches_not_what_the_tree_holds() {
    let mut visited = Vec::new();
    for n in [1_000, 100_000] {
        let (fs, dir) = tagged_tree(n, 10, 0);
        let before = fs.steps();
        let r = fs
            .query(dir, b"tag", &Term::Eq(&7u64.to_le_bytes()), None, 1000)
            .unwrap();
        assert_eq!(r.hits.len(), 10);
        assert!(!r.more && r.resume.is_none());
        visited.push(fs.steps() - before);
    }
    // ten entries and one parent step each (the file's parent is the directory): about 20, the same at both sizes
    assert_eq!(visited[0], visited[1], "{visited:?}");
    assert!(visited[0] <= 30, "{visited:?}");
}

#[test]
fn a_query_stops_at_its_budget_with_a_cursor_and_resumes() {
    let (fs, dir) = tagged_tree(0, 3, 20_000);
    let term = Term::Eq(&7u64.to_le_bytes());
    let before = fs.steps();
    let first = fs.query(dir, b"tag", &term, None, 1000).unwrap();
    let spent = fs.steps() - before;
    assert!(first.more, "the budget ran out");
    let cursor = first
        .resume
        .as_ref()
        .map(|(k, i)| (k.to_vec(), *i))
        .expect("a resume cursor");
    assert!(
        spent <= QUERY_BUDGET as u64 + 8,
        "{spent} steps in one call"
    );
    // paging on from the cursor reaches the end, and finds the three that are below `dir`
    let mut hits = first.hits.len();
    let mut after = cursor;
    let mut calls = 1;
    loop {
        let r = fs
            .query(dir, b"tag", &term, Some((&after.0, after.1)), 1000)
            .unwrap();
        hits += r.hits.len();
        calls += 1;
        if !r.more {
            break;
        }
        after = r
            .resume
            .as_ref()
            .map(|(k, i)| (k.to_vec(), *i))
            .or_else(|| r.hits.last().map(|h| (h.key.to_vec(), h.id)))
            .unwrap();
    }
    assert_eq!(hits, 3);
    assert!(calls >= 2);
}

// ------------------------------------------------------------------------------------------------ query against the scan

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn all_nodes(fs: &Fs) -> Vec<NodeId> {
    let mut out = vec![ROOT];
    let mut i = 0;
    while i < out.len() {
        let d = out[i];
        i += 1;
        if let Ok(es) = fs.dir_list(d, None, usize::MAX) {
            for (n, _) in es {
                out.push(fs.lookup(d, &n).unwrap());
            }
        }
    }
    out
}

fn paged(
    fs: &Fs,
    dir: NodeId,
    index: &[u8],
    term: &Term,
    page: usize,
) -> Vec<(Vec<u8>, NodeId, Vec<u8>)> {
    let mut got = Vec::new();
    let mut after: Option<(Vec<u8>, NodeId)> = None;
    loop {
        let r = fs
            .query(
                dir,
                index,
                term,
                after.as_ref().map(|(k, i)| (k.as_slice(), *i)),
                page,
            )
            .unwrap();
        got.extend(
            r.hits
                .iter()
                .map(|h| (h.key.to_vec(), h.id, h.path.to_vec())),
        );
        if !r.more {
            return got;
        }
        after = r
            .resume
            .map(|(k, i)| (k.to_vec(), i))
            .or_else(|| r.hits.last().map(|h| (h.key.to_vec(), h.id)));
    }
}

#[test]
fn query_paged_to_the_end_equals_the_scan_of_every_node() {
    let names: [&[u8]; 4] = [b"a", b"b", b"c", b"d"];
    let attrs: [&[u8]; 2] = [b"x", b"y"];
    let mut matched = 0;
    for seed in 1..=200u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut fs = Fs::new(big()).unwrap();
        for step in 0..120 {
            let nodes = all_nodes(&fs);
            let dirs: Vec<NodeId> = nodes
                .iter()
                .copied()
                .filter(|&n| fs.dir_list(n, None, 1).is_ok())
                .collect();
            let pick = |rng: &mut Rng, v: &[NodeId]| v[rng.below(v.len() as u64) as usize];
            fs.set_time(rng.below(6));
            match rng.below(11) {
                0 | 1 => {
                    let d = pick(&mut rng, &dirs);
                    let _ = fs.create_file(d, names[rng.below(4) as usize]);
                }
                2 => {
                    let d = pick(&mut rng, &dirs);
                    let _ = fs.mkdir(d, names[rng.below(4) as usize]);
                }
                3 => {
                    let d = pick(&mut rng, &dirs);
                    let _ = fs.unlink(d, names[rng.below(4) as usize]);
                }
                4 => {
                    let (a, b) = (pick(&mut rng, &dirs), pick(&mut rng, &dirs));
                    let _ = fs.rename(
                        a,
                        names[rng.below(4) as usize],
                        b,
                        names[rng.below(4) as usize],
                    );
                }
                5 => {
                    let n = pick(&mut rng, &nodes);
                    let data = vec![1u8; rng.below(5) as usize];
                    let _ = fs.write(n, rng.below(4), &data);
                }
                6 => {
                    let n = pick(&mut rng, &nodes);
                    let _ = fs.set_size(n, rng.below(6));
                }
                7 | 8 => {
                    let n = pick(&mut rng, &nodes);
                    let name = attrs[rng.below(2) as usize];
                    let (ty, val) = match rng.below(3) {
                        0 => (AttrType::U64, rng.below(4).to_le_bytes().to_vec()),
                        1 => (AttrType::Text, names[rng.below(4) as usize].to_vec()),
                        _ => (AttrType::Bytes, vec![rng.below(3) as u8]),
                    };
                    let _ = fs.attr_set(n, name, ty, &val);
                }
                9 => {
                    let n = pick(&mut rng, &nodes);
                    let _ = fs.attr_remove(n, attrs[rng.below(2) as usize]);
                }
                _ => {
                    let ty =
                        [AttrType::U64, AttrType::Text, AttrType::Bytes][rng.below(3) as usize];
                    let _ = fs.make_index(attrs[rng.below(2) as usize], ty);
                }
            }
            if step % 4 != 3 {
                continue;
            }
            let nodes = all_nodes(&fs);
            let dirs: Vec<NodeId> = nodes
                .iter()
                .copied()
                .filter(|&n| fs.dir_list(n, None, 1).is_ok())
                .collect();
            for index in [&b"name"[..], b"size", b"mtime", b"x", b"y"] {
                let dir = pick(&mut rng, &dirs);
                let v = |r: &mut Rng| -> Vec<u8> {
                    match index {
                        b"name" => names[r.below(4) as usize].to_vec(),
                        b"x" | b"y" => r.below(4).to_le_bytes().to_vec(),
                        _ => r.below(6).to_le_bytes().to_vec(),
                    }
                };
                let term = match rng.below(3) {
                    0 => OwnedTerm::Eq(v(&mut rng)),
                    1 => OwnedTerm::Range { lo: None, hi: None },
                    _ => OwnedTerm::Range {
                        lo: Some(v(&mut rng)),
                        hi: Some(v(&mut rng)),
                    },
                };
                let term = term.term();
                let want = fs.query_by_scan(dir, index, &term);
                let ctx = format!(
                    "seed {seed} step {step} index {:?} dir {dir} {term:?}",
                    String::from_utf8_lossy(index)
                );
                match want {
                    Err(e) => {
                        // an index that is not there, or a term that does not fit its type (the indexes of text and bytes take any bytes)
                        assert_eq!(
                            fs.query(dir, index, &term, None, 1000).unwrap_err(),
                            e,
                            "{ctx}"
                        );
                    }
                    Ok(want) => {
                        let want: Vec<_> = want
                            .iter()
                            .map(|h| (h.key.to_vec(), h.id, h.path.to_vec()))
                            .collect();
                        matched += want.len();
                        for page in [1000, 3] {
                            assert_eq!(
                                paged(&fs, dir, index, &term, page),
                                want,
                                "{ctx} page {page}"
                            );
                        }
                    }
                }
            }
        }
    }
    assert!(
        matched > 2000,
        "the walk matched only {matched} entries: it tests too little"
    );
}

#[test]
fn a_table_of_owners_that_cannot_grow_answers_no_memory_and_is_unchanged() {
    let mut fs = Fs::new(Limits::default()).unwrap();
    let a = fs.owner_open(ROOT_OWNER, 0).unwrap();
    let before = fs.owner_count();
    fs.refuse_owner_growth(true);
    assert_eq!(fs.owner_open(a, 0), Err(Error::NoMemory));
    assert_eq!(fs.owner_open(ROOT_OWNER, 0), Err(Error::NoMemory));
    assert_eq!(fs.owner_count(), before, "no owner was added");
    // (the parent's count of living kids is unchanged: `a` is still released by its one connection alone)
    fs.owner_release(a);
    assert_eq!(fs.owner_count(), before - 1);
    // a slot that was freed is reused with no growth, under a new id
    let b = fs.owner_open(ROOT_OWNER, 0).unwrap();
    assert_ne!(b, a, "the id of a gone owner is not made again");
    assert_eq!(fs.owner_usage(a), None);
    fs.refuse_owner_growth(false);
    assert!(fs.owner_open(ROOT_OWNER, 0).is_ok());
}

#[test]
fn make_index_visits_the_nodes_that_have_the_attribute_not_every_node() {
    let mut visited = Vec::new();
    for n in [1_000, 100_000] {
        let mut fs = Fs::new(big()).unwrap();
        for i in 0..n {
            fs.create_file(ROOT, format!("p{i}").as_bytes()).unwrap();
        }
        for i in 0..10 {
            let f = fs.create_file(ROOT, format!("t{i}").as_bytes()).unwrap();
            fs.attr_set(f, b"tag", AttrType::U64, &1u64.to_le_bytes())
                .unwrap();
        }
        let before = fs.steps();
        fs.make_index(b"tag", AttrType::U64).unwrap();
        visited.push(fs.steps() - before);
        let r = fs
            .query(ROOT, b"tag", &Term::Eq(&1u64.to_le_bytes()), None, 1000)
            .unwrap();
        assert_eq!(r.hits.len(), 10, "the back-fill found them");
    }
    assert_eq!(visited, [20, 20], "ten nodes, twice, at either size");
}

/// STR9: the account's list of files with spare grant is walked a step or two for a refused file, and an owner's release walks its own files and its own spares:
/// neither follows the number of files the tree holds.
#[test]
fn the_spare_lists_are_walked_for_their_own_owner_only() {
    let (mut victim_steps, mut release_steps) = (Vec::new(), Vec::new());
    for n in [1_000usize, 50_000] {
        let mut fs = Fs::new(big()).unwrap();
        fs.set_held_limit(1 << 40);
        // `n` files of the root owner, each with a grant of its own to spare (a grant over a byte that is used)
        for i in 0..n {
            let f = fs.create_file(ROOT, format!("f{i}").as_bytes()).unwrap();
            fs.grant(f, 0, 1).unwrap();
        }
        let acct = fs.owner_open(ROOT_OWNER, 0).unwrap();
        fs.set_actor(acct);
        let mine = fs.create_file(ROOT, b"mine").unwrap();
        let theirs = fs.create_file(ROOT, b"theirs").unwrap();
        fs.grant(mine, 0, 1).unwrap();
        fs.grant(theirs, 0, 1).unwrap();
        fs.set_actor(ROOT_OWNER);
        let before = fs.steps();
        let v = fs.spare_victim(mine).expect("the account's other file");
        assert_eq!(v, theirs);
        victim_steps.push(fs.steps() - before);
        let before = fs.steps();
        fs.owner_release(acct);
        release_steps.push(fs.steps() - before);
        // the heir (the root owner) has them all now, and `mine` is a victim of one of the others
        assert!(fs.spare_victim(mine).is_some());
    }
    assert_eq!(
        victim_steps[0], victim_steps[1],
        "the same work at either size"
    );
    assert!(victim_steps[0] <= 3, "{victim_steps:?}");
    assert_eq!(
        release_steps[0], release_steps[1],
        "the same work at either size"
    );
    // (the account's two files, each walked on the node list and on the spare list)
    assert!(release_steps[0] <= 8, "{release_steps:?}");
}
