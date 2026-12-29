//! FA7 (FA0 "fail the N-th allocation"): every mutating operation of the filesystem is run with each of its allocations failing in turn, in a child process per
//! (scenario, N). A refusal is `NoMemory` (never a success after a silent retry) and leaves the volume as it was: the tree root, the pool's free set, retired list and
//! promises, the counters and everything a caller can read. An allocation that cannot fail aborts the child.
use doofs::{AttrType, Error, Fs, FsError, Limits, NodeId, ROOT};
use fsfmt::{mkfs, mount, DevError, Device, MemDevice, BLOCK};
use std::fmt::Write as _;
use std::sync::atomic::Ordering;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

/// The disk of the fake: what it allocates is not the code under test.
struct Disk(MemDevice);

fn exempt<T>(f: impl FnOnce() -> T) -> T {
    failalloc::EXEMPT.fetch_add(1, Ordering::Relaxed);
    let r = f();
    failalloc::EXEMPT.fetch_sub(1, Ordering::Relaxed);
    r
}

impl Device for Disk {
    fn blocks(&self) -> u64 {
        self.0.blocks()
    }
    fn read(&mut self, a: u64, b: &mut [u8; BLOCK]) -> Result<(), DevError> {
        exempt(|| self.0.read(a, b))
    }
    fn write(&mut self, a: u64, d: &[u8; BLOCK]) -> Result<(), DevError> {
        exempt(|| self.0.write(a, d))
    }
    fn flush(&mut self) -> Result<(), DevError> {
        self.0.flush()
    }
}

const BLOCKS: u64 = 600;
/// The files of `d`; `big` is the node after them (the root is 0, `d` and `e` are 1 and 2).
const FILES: u32 = 20;
const BIG_ID: NodeId = 3 + FILES as NodeId;
/// Each of the first `DENSE` allocations of a scenario is failed; past them, `SPARSE` of the rest, evenly spaced (an operation makes thousands, a key and a value of
/// each tree node it reads, from a handful of places).
const DENSE: usize = 50;
const SPARSE: usize = 40;
const LONG: &[u8] = &[b'n'; 200];

fn limits() -> Limits {
    Limits {
        max_nodes: 1000,
        max_bytes: 4 << 20,
        max_file: 2 << 20,
        max_meta: 1 << 20,
    }
}

/// A volume with something of everything, some of it big enough for a tree of several levels.
fn world() -> Fs<Disk> {
    let mut dev = MemDevice::new(BLOCKS);
    mkfs(&mut dev, *b"alloc-fail-uuid!", "a").unwrap();
    let mut fs = Fs::open(mount(Disk(dev)).unwrap(), limits()).unwrap();
    fs.set_time(7);
    let d = fs.mkdir(ROOT, b"d").unwrap();
    fs.mkdir(ROOT, b"e").unwrap();
    for i in 0..FILES {
        let f = fs
            .create_file(d, format!("file-{i:02}").as_bytes())
            .unwrap();
        fs.write(f, 0, b"hello").unwrap();
    }
    let big = fs.create_file(ROOT, b"big").unwrap();
    fs.write(big, 0, &vec![3u8; 12 * BLOCK]).unwrap();
    for i in 0..5u32 {
        // (the first is short: it is the indexed one)
        let len = if i == 0 { 20 } else { 700 };
        fs.attr_set(
            big,
            format!("a{i:02}").as_bytes(),
            AttrType::Bytes,
            &vec![i as u8; len],
        )
        .unwrap();
    }
    fs.attr_set(big, b"long", AttrType::Bytes, &[9; 3000])
        .unwrap();
    for i in 0..FILES / 2 {
        let f = fs.lookup(d, format!("file-{i:02}").as_bytes()).unwrap();
        fs.attr_set(f, b"weight", AttrType::U64, &u64::from(i).to_le_bytes())
            .unwrap();
    }
    fs.make_index(b"a00", AttrType::Bytes).unwrap();
    fs.symlink(d, b"ln", b"file-01", ROOT).unwrap();
    fs.create_file(ROOT, b"held").unwrap();
    fs.commit().unwrap();
    // (something retired since the commit, so that a rollback has a list to keep as it was)
    fs.create_file(ROOT, b"after").unwrap();
    fs
}

/// Everything about the volume a caller can read, and the pool.
fn state(fs: &mut Fs<Disk>) -> String {
    let mut s = String::new();
    let mut dirs = vec![(ROOT, String::new())];
    while let Some((dir, path)) = dirs.pop() {
        for (name, kind, id) in fs.read_dir_ids(dir, None, usize::MAX).unwrap().iter() {
            let (name, kind, id) = (&name[..], *kind, *id);
            let p = format!("{path}/{}", String::from_utf8_lossy(name));
            let size = fs.size(id).unwrap();
            write!(s, "{p} {id} {kind:?} {size} {}", fs.mtime(id).unwrap()).unwrap();
            if kind == doofs::Kind::File {
                write!(s, " {:?}", fs.read(id, 0, size as usize).unwrap()).unwrap();
            }
            let names = fs.attr_list(id).unwrap();
            for a in names.iter() {
                write!(s, " {a:?}={:?}", fs.attr_get(id, a).unwrap()).unwrap();
            }
            s.push('\n');
            if kind == doofs::Kind::Dir {
                dirs.push((id, p));
            }
        }
    }
    let c = fs.counters();
    let pool = &fs.vol.pool;
    let mut free: Vec<u64> = pool.free_list().to_vec();
    free.sort_unstable();
    write!(
        s,
        "{c:?} root={:?} free={free:?} retired={} reserved={} available={} gen={}",
        fs.vol.tree.root(),
        pool.retired_blocks(),
        pool.reserved(),
        pool.available(),
        pool.open_gen
    )
    .unwrap();
    s
}

type Op = fn(&mut Fs<Disk>) -> Result<(), FsError>;
type Prep = fn(&mut Fs<Disk>);

fn id(fs: &mut Fs<Disk>, path: &[&[u8]]) -> Result<NodeId, FsError> {
    fs.walk(ROOT, path)
}

fn none(_: &mut Fs<Disk>) {}

const SCENARIOS: &[(&str, Prep, Op)] = &[
    ("create", none, |fs| fs.create_file(ROOT, LONG).map(drop)),
    ("mkdir", none, |fs| fs.mkdir(ROOT, LONG).map(drop)),
    ("symlink", none, |fs| {
        fs.symlink(ROOT, b"l", &[b'a'; 200], ROOT).map(drop)
    }),
    ("unlink_big", none, |fs| fs.unlink(ROOT, b"big")),
    ("unlink_dir", none, |fs| fs.unlink(ROOT, b"e")),
    (
        "unlink_held",
        |fs| {
            let h = fs.lookup(ROOT, b"held").unwrap();
            fs.retain(h).unwrap();
        },
        |fs| fs.unlink(ROOT, b"held"),
    ),
    ("rename", none, |fs| fs.rename(ROOT, b"big", ROOT, LONG)),
    ("rename_over_big", none, |fs| {
        let d = id(fs, &[b"d"])?;
        fs.rename(d, b"file-00", ROOT, b"big")
    }),
    ("rename_noreplace", none, |fs| {
        let d = id(fs, &[b"d"])?;
        fs.rename_noreplace(d, b"file-00", ROOT, b"moved")
    }),
    ("write", none, |fs| {
        let big = id(fs, &[b"big"])?;
        fs.write(big, 11 * BLOCK as u64 + 5, &[1; 3 * BLOCK])
            .map(drop)
    }),
    ("shrink", none, |fs| {
        let big = id(fs, &[b"big"])?;
        fs.set_size(big, 100)
    }),
    ("grow", none, |fs| {
        let big = id(fs, &[b"big"])?;
        fs.set_size(big, 20 * BLOCK as u64)
    }),
    ("set_readonly", none, |fs| {
        let big = id(fs, &[b"big"])?;
        fs.set_readonly(big)
    }),
    ("attr_set", none, |fs| {
        let big = id(fs, &[b"big"])?;
        fs.attr_set(big, b"long", AttrType::Bytes, &[1; 4000])
    }),
    ("attr_set_indexed", none, |fs| {
        let big = id(fs, &[b"big"])?;
        fs.attr_set(big, b"a00", AttrType::Bytes, b"new")
    }),
    ("attr_remove", none, |fs| {
        let big = id(fs, &[b"big"])?;
        fs.attr_remove(big, b"long")
    }),
    ("make_index", none, |fs| {
        fs.make_index(b"weight", AttrType::U64)
    }),
    (
        "release_reaps",
        |fs| {
            let big = fs.lookup(ROOT, b"big").unwrap();
            assert_eq!(big, BIG_ID);
            fs.retain(big).unwrap();
            fs.unlink(ROOT, b"big").unwrap();
        },
        |fs| fs.release(BIG_ID),
    ),
    ("retain", none, |fs| {
        let big = id(fs, &[b"big"])?;
        fs.retain(big)
    }),
    ("read", none, |fs| {
        let big = id(fs, &[b"big"])?;
        fs.read(big, 100, 8 * BLOCK).map(drop)
    }),
    ("listing", none, |fs| {
        let d = id(fs, &[b"d"])?;
        fs.read_dir_ids(d, None, 128).map(drop)
    }),
    ("attr_list", none, |fs| {
        let big = id(fs, &[b"big"])?;
        fs.attr_list(big).map(drop)
    }),
    ("query", none, |fs| {
        fs.query(
            ROOT,
            b"name",
            &doofs::Term::Range { lo: None, hi: None },
            None,
            1000,
        )
        .map(drop)
    }),
];

#[test]
fn child_entry() {
    let Some(spec) = failalloc::child_spec() else {
        return;
    };
    let (_, prep, op) = SCENARIOS.iter().find(|s| s.0 == spec.name).unwrap();
    // the allocation this child fails: the `n`-th of the runner is an allocation of the operation, spaced out past `DENSE`
    let nth = if spec.n <= DENSE {
        spec.n
    } else {
        let mut fs = world();
        prep(&mut fs);
        failalloc::start(usize::MAX);
        failalloc::arm();
        let r = op(&mut fs);
        let total = failalloc::disarm();
        assert_eq!(r, Ok(()), "scenario {}: the operation runs", spec.name);
        DENSE + (spec.n - DENSE) * (total.saturating_sub(DENSE) / SPARSE).max(1)
    };
    let mut fs = world();
    prep(&mut fs);
    let before = state(&mut fs);
    failalloc::start(nth);
    failalloc::set_persist(spec.persist);
    failalloc::arm();
    let r = op(&mut fs);
    let made = failalloc::disarm();
    failalloc::set_persist(false);
    failalloc::start(0);
    let refused = made >= nth;
    if refused {
        assert_eq!(
            r,
            Err(FsError::Fs(Error::NoMemory)),
            "scenario {}: allocation {} was refused and the operation did not say so",
            spec.name,
            nth
        );
        let after = state(&mut fs);
        assert!(
            before == after,
            "scenario {}: the refusal of allocation {} changed the volume",
            spec.name,
            nth
        );
    } else {
        assert_eq!(r, Ok(()), "scenario {}: the operation runs", spec.name);
    }
    // (a release that could not free its node leaves it for later: the hold is gone, and `reap_unheld` frees it)
    if refused && spec.name == "release_reaps" {
        assert_eq!(
            fs.reap_unheld(BIG_ID),
            Ok(()),
            "scenario release_reaps: again"
        );
        assert_eq!(
            fs.size(BIG_ID),
            Err(FsError::Fs(Error::NotFound)),
            "the node is gone"
        );
    }
    // (and the operation goes through afterwards, from whatever the refusal left)
    if refused && spec.name != "release_reaps" {
        assert_eq!(op(&mut fs), Ok(()), "scenario {}: again", spec.name);
    }
    failalloc::start(0);
    // (the runner ends a scenario when a child's count is below its `n`)
    println!("ALLOCS={}", if refused { spec.n } else { spec.n - 1 });
}

#[test]
fn every_operation_refuses_and_changes_nothing() {
    if failalloc::child_spec().is_some() {
        return;
    }
    let names: Vec<&str> = SCENARIOS.iter().map(|s| s.0).collect();
    let rep = failalloc::Runner::from_env("child_entry")
        .site_crates(&["doofs::", "fsfmt::"])
        .persist(true)
        .run(&names);
    assert!(
        rep.findings.is_empty(),
        "{} findings:\n{}",
        rep.findings.len(),
        rep.findings[..rep.findings.len().min(20)].join("\n")
    );
    println!("{}", rep.summary.join("\n"));
}
