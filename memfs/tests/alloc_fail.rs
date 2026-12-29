//! FA6 (FA0 "fail the N-th allocation"): every mutating operation of the tree is run with each of its allocations failing in turn, in a child process per
//! (scenario, N). A refusal is `NoMemory` and leaves the tree as it was (every node, its attributes, the counters, the owners and every index), and the
//! same operation then succeeds; an allocation that cannot fail aborts the child; a release path makes no allocation at all.
use memfs::{AttrType, Error, Fs, Kind, Limits, NodeId, Term, ROOT};
use std::collections::BTreeMap;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

// ------------------------------------------------------------------------------------------------ the tree, as a test sees it

/// Everything a caller can learn about the tree.
#[derive(Debug, PartialEq, Eq, Default)]
struct State {
    /// By path: kind, size, mtime, data or link target, attributes.
    nodes: BTreeMap<Vec<u8>, String>,
    counters: String,
    indexes: String,
    queries: Vec<String>,
}

fn walk(fs: &Fs, dir: NodeId, path: &[u8], out: &mut BTreeMap<Vec<u8>, String>) {
    for (name, kind) in fs.read_dir(dir, None, usize::MAX).unwrap().iter() {
        let id = fs.lookup(dir, name).unwrap();
        let mut p = path.to_vec();
        p.push(b'/');
        p.extend_from_slice(name);
        let mut text = format!(
            "{id} {kind:?} size={} mtime={}",
            fs.size(id).unwrap(),
            fs.mtime(id).unwrap()
        );
        if *kind == Kind::File {
            text += &format!(" data={:?}", &fs.read(id, 0, 1 << 20).unwrap()[..]);
        }
        if *kind == Kind::Symlink {
            text += &format!(" target={:?}", fs.read_link(id).unwrap());
        }
        for a in attr_names(fs, id) {
            let (ty, v) = fs.attr_get(id, &a).unwrap();
            text += &format!(" {:?}={ty:?}:{:?}", a, v);
        }
        out.insert(p.clone(), text);
        if *kind == Kind::Dir {
            walk(fs, id, &p, out);
        }
    }
}

fn state(fs: &Fs) -> State {
    let mut s = State::default();
    walk(fs, ROOT, b"", &mut s.nodes);
    s.counters = format!(
        "live={} bytes={} meta={} structure={} sockets={} owners={} usage={:?}",
        fs.node_count(),
        fs.bytes_used(),
        fs.meta_used(),
        fs.structure_meta(),
        fs.socket_count(),
        fs.owner_count(),
        fs.owner_usage(memfs::ROOT_OWNER),
    );
    let mut names: Vec<Vec<u8>> = vec![b"name".to_vec(), b"size".to_vec(), b"mtime".to_vec()];
    for (n, t) in indexes(fs) {
        s.indexes += &format!("{n:?}:{t:?};");
        names.push(n);
    }
    for index in names {
        let term = all_of();
        let hits = query_text(fs, &index, &term);
        let scan = scan_text(fs, &index, &term);
        assert_eq!(hits, scan, "the index {index:?} agrees with the tree");
        s.queries.push(hits);
    }
    s
}

fn fresh() -> Fs {
    Fs::new(Limits::default()).unwrap()
}

fn attr_names(fs: &Fs, id: NodeId) -> Vec<Vec<u8>> {
    fs.attr_list(id).unwrap().map(<[u8]>::to_vec).collect()
}

fn indexes(fs: &Fs) -> Vec<(Vec<u8>, AttrType)> {
    fs.indexes().map(|(n, t)| (n.to_vec(), t)).collect()
}

fn all_of() -> Term<'static> {
    Term::Range { lo: None, hi: None }
}

fn query_text(fs: &Fs, index: &[u8], term: &Term<'_>) -> String {
    let r = fs.query(ROOT, index, term, None, 1000).unwrap();
    assert!(!r.more);
    r.hits
        .iter()
        .map(|h| format!("{}:{:?}:{:?};", h.id, &h.key[..], &h.path[..]))
        .collect()
}

fn scan_text(fs: &Fs, index: &[u8], term: &Term<'_>) -> String {
    let r = fs.query_by_scan(ROOT, index, term).unwrap();
    r.iter()
        .map(|h| format!("{}:{:?}:{:?};", h.id, &h.key[..], &h.path[..]))
        .collect()
}

// ------------------------------------------------------------------------------------------------ the scenarios

const LONG: &[u8] = &[b'n'; 200];

/// A tree with something of everything: directories, files with bytes and attributes, a symlink, a socket, two indexes.
fn world() -> Fs {
    let mut fs = fresh();
    fs.set_time(7);
    let d = fs.mkdir(ROOT, b"d").unwrap();
    let e = fs.mkdir(ROOT, b"e").unwrap();
    for i in 0..40u32 {
        let f = fs
            .create_file(d, format!("file-{i:02}").as_bytes())
            .unwrap();
        fs.write(f, 0, b"hello").unwrap();
    }
    fs.create_file(e, b"target").unwrap();
    let x = fs.lookup(d, b"file-00").unwrap();
    fs.attr_set(x, b"colour", AttrType::Text, b"red").unwrap();
    fs.attr_set(x, b"weight", AttrType::U64, &5u64.to_le_bytes())
        .unwrap();
    fs.make_index(b"weight", AttrType::U64).unwrap();
    fs.make_index(b"colour", AttrType::Text).unwrap();
    fs.symlink(d, b"ln", b"file-01", ROOT).unwrap();
    fs.mkdir(ROOT, b"empty").unwrap();
    fs.create_file(ROOT, b"gone").unwrap();
    fs.unlink(ROOT, b"gone").unwrap();
    fs.set_time(9);
    fs
}

fn id(fs: &Fs, dir: &[u8], name: &[u8]) -> (NodeId, NodeId) {
    let d = fs.lookup(ROOT, dir).unwrap();
    (d, fs.lookup(d, name).unwrap())
}

type Op = fn(&mut Fs) -> Result<(), Error>;

/// (name, the operation, whether it is a release path: it must not allocate at all)
const SCENARIOS: &[(&str, Op, bool)] = &[
    ("create", |fs| fs.create_file(ROOT, LONG).map(drop), false),
    (
        "create_in_a_full_dir",
        |fs| {
            let d = fs.lookup(ROOT, b"d")?;
            fs.create_file(d, b"one-more").map(drop)
        },
        false,
    ),
    (
        "create_in_a_new_slot",
        |fs| fs.create_file(ROOT, b"new-b").map(drop),
        false,
    ),
    ("mkdir", |fs| fs.mkdir(ROOT, LONG).map(drop), false),
    (
        "image",
        |fs| fs.add_image_file(ROOT, LONG, 0, 3).map(drop),
        false,
    ),
    (
        "symlink",
        |fs| fs.symlink(ROOT, LONG, b"d/file-00", ROOT).map(drop),
        false,
    ),
    (
        "mksock",
        |fs| fs.mksock(ROOT, LONG, 0o600, 1, 77, None).map(drop),
        false,
    ),
    (
        "rename_in_a_dir",
        |fs| {
            let d = fs.lookup(ROOT, b"d")?;
            fs.rename(d, b"file-00", d, LONG)
        },
        false,
    ),
    (
        "rename_across",
        |fs| {
            let (d, e) = (fs.lookup(ROOT, b"d")?, fs.lookup(ROOT, b"e")?);
            fs.rename(d, b"file-00", e, LONG)
        },
        false,
    ),
    (
        "rename_replace",
        |fs| {
            let (d, e) = (fs.lookup(ROOT, b"d")?, fs.lookup(ROOT, b"e")?);
            fs.rename(d, b"file-00", e, b"target")
        },
        false,
    ),
    (
        "rename_into_empty",
        |fs| {
            let (d, e) = (fs.lookup(ROOT, b"d")?, fs.lookup(ROOT, b"empty")?);
            fs.rename(d, b"file-00", e, b"x")
        },
        false,
    ),
    (
        "unlink",
        |fs| {
            let d = fs.lookup(ROOT, b"d")?;
            fs.unlink(d, b"file-00")
        },
        true,
    ),
    (
        "release",
        |fs| {
            let (d, f) = id(fs, b"d", b"file-00");
            fs.retain(f)?;
            fs.unlink(d, b"file-00")?;
            fs.release(f);
            Ok(())
        },
        true,
    ),
    (
        "unlink_every_file",
        |fs| {
            let d = fs.lookup(ROOT, b"d")?;
            for i in 0..40u32 {
                fs.unlink(d, format_two(i))?;
            }
            Ok(())
        },
        true,
    ),
    (
        "attr_set_new",
        |fs| {
            let (_, f) = id(fs, b"d", b"file-02");
            fs.attr_set(f, b"shape", AttrType::Text, b"round")
        },
        false,
    ),
    (
        "attr_set_indexed",
        |fs| {
            let (_, f) = id(fs, b"d", b"file-02");
            fs.attr_set(f, b"colour", AttrType::Text, b"blue")
        },
        false,
    ),
    (
        "attr_set_replace",
        |fs| {
            let (_, f) = id(fs, b"d", b"file-00");
            fs.attr_set(f, b"colour", AttrType::Text, &[b'z'; 250])
        },
        false,
    ),
    (
        "attr_remove",
        |fs| {
            let (_, f) = id(fs, b"d", b"file-00");
            fs.attr_remove(f, b"colour")
        },
        true,
    ),
    (
        "make_index",
        |fs| {
            let (_, f) = id(fs, b"d", b"file-03");
            let _ = f;
            fs.make_index(b"shape", AttrType::Text)
        },
        false,
    ),
    (
        "make_index_backfill",
        |fs| fs.make_index(b"later", AttrType::Bytes),
        false,
    ),
    (
        "write_grow",
        |fs| {
            let (_, f) = id(fs, b"d", b"file-00");
            fs.write(f, 40_000, b"end").map(drop)
        },
        false,
    ),
    (
        "set_size_shrink",
        |fs| {
            let (_, f) = id(fs, b"d", b"file-00");
            fs.set_size(f, 1)
        },
        false,
    ),
    (
        "owner_open",
        |fs| fs.owner_open(memfs::ROOT_OWNER, 0).map(drop),
        false,
    ),
];

fn format_two(i: u32) -> &'static [u8] {
    const NAMES: [&str; 40] = [
        "file-00", "file-01", "file-02", "file-03", "file-04", "file-05", "file-06", "file-07",
        "file-08", "file-09", "file-10", "file-11", "file-12", "file-13", "file-14", "file-15",
        "file-16", "file-17", "file-18", "file-19", "file-20", "file-21", "file-22", "file-23",
        "file-24", "file-25", "file-26", "file-27", "file-28", "file-29", "file-30", "file-31",
        "file-32", "file-33", "file-34", "file-35", "file-36", "file-37", "file-38", "file-39",
    ];
    NAMES[i as usize].as_bytes()
}

#[test]
fn child_entry() {
    let Some(spec) = failalloc::child_spec() else {
        return;
    };
    let (_, op, release) = SCENARIOS.iter().find(|s| s.0 == spec.name).unwrap();
    let mut fs = world();
    // (make_index_backfill needs attributes of that name)
    if spec.name == "make_index" || spec.name == "make_index_backfill" {
        for i in 0..40 {
            let (_, f) = id(&fs, b"d", format_two(i));
            fs.attr_set(f, b"shape", AttrType::Text, b"sq").unwrap();
            fs.attr_set(f, b"later", AttrType::Bytes, &[i as u8; 9])
                .unwrap();
        }
    }
    match spec.name.as_str() {
        // (the one free slot is taken: the node needs a new one, and the free list a place for it)
        "create_in_a_new_slot" => drop(fs.create_file(ROOT, b"new-a").unwrap()),
        // (the owner table is full: opening another grows it)
        "owner_open" => {
            for _ in 0..3 {
                fs.owner_open(memfs::ROOT_OWNER, 0).unwrap();
            }
        }
        _ => {}
    }
    let before = state(&fs);
    failalloc::start(spec.n);
    failalloc::set_persist(spec.persist);
    failalloc::arm();
    let r = op(&mut fs);
    let made = failalloc::disarm();
    failalloc::set_persist(false);
    failalloc::start(0);
    if *release {
        assert_eq!(made, 0, "scenario {}: a release path allocated", spec.name);
    }
    match r {
        Ok(()) => {}
        Err(e) => {
            assert_eq!(
                e,
                Error::NoMemory,
                "scenario {}: the refusal is NoMemory",
                spec.name
            );
            assert_eq!(
                state(&fs),
                before,
                "scenario {}: a refusal changed the tree (failing allocation {})",
                spec.name,
                spec.n
            );
            assert_eq!(
                fs.take_dead_handle(),
                None,
                "scenario {}: a refusal gave a handle away",
                spec.name
            );
            op(&mut fs)
                .unwrap_or_else(|e| panic!("scenario {}: the retry failed: {e:?}", spec.name));
        }
    }
    // (whatever happened, the indexes agree with the tree)
    state(&fs);
    println!("ALLOCS={made}");
}

#[test]
fn every_allocation_of_every_operation_can_fail() {
    let names: Vec<&str> = SCENARIOS.iter().map(|s| s.0).collect();
    let rep = failalloc::Runner::from_env("child_entry")
        .site_crates(&["memfs::", "falloc::"])
        .persist(true)
        .run(&names);
    for l in &rep.summary {
        println!("{l}");
    }
    assert!(rep.findings.is_empty(), "{}", rep.findings.join("\n"));
}
