//! IOL2 (OD410 (2)): the depth of a directory tree is bounded by the volume, not by a figure of ours. A parent walk calls a chain longer
//! than the volume's live nodes a cycle, and no shorter one. Five thousand levels (the old figure was 4096) are walked by `depth_below`,
//! the check a rename makes against moving a directory into itself, a `symlink` (its target is checked against the depth), and a query
//! from the top.

use doofs::{Fs, FsError, Term};
use fsfmt::{mkfs, mount, MemDevice};
use memfs::{Error, Limits};

/// `check_fs`'s problems, as plain strings.
fn check_fs<D: fsfmt::Device>(f: &mut doofs::Fs<D>) -> Vec<String> {
    let found = doofs::fsck::check_fs(f).expect("memory for the check");
    found.iter().map(|p| p.to_string()).collect()
}

const LEVELS: u64 = 5000;

fn limits() -> Limits {
    Limits {
        max_nodes: usize::MAX,
        max_bytes: 1 << 30,
        max_file: 1 << 30,
        max_meta: 1 << 30,
    }
}

/// A chain `d/d/d/...` of `LEVELS` directories with a file `leaf` at the bottom; the ids of the top and the bottom directory.
fn deep() -> (Fs<MemDevice>, u64, u64, u64) {
    let mut d = MemDevice::new(6000);
    mkfs(&mut d, [6; 16], "depth").unwrap();
    let mut f = Fs::open(mount(d).unwrap(), limits()).unwrap();
    let top = f.mkdir(0, b"d").unwrap();
    let mut at = top;
    for _ in 1..LEVELS {
        at = f.mkdir(at, b"d").unwrap();
    }
    let leaf = f.create_file(at, b"leaf").unwrap();
    (f, top, at, leaf)
}

#[test]
fn a_directory_chain_of_five_thousand_levels_is_walked_whole() {
    let (mut f, top, bottom, leaf) = deep();
    // depth_below: the bottom is LEVELS levels below the root, LEVELS - 1 below the top
    assert_eq!(f.depth_below(bottom, 0).unwrap(), LEVELS as usize);
    assert_eq!(f.depth_below(bottom, top).unwrap(), LEVELS as usize - 1);
    // a link at the bottom may climb 1365 levels (the longest target, 4094 bytes, is 1365 `..`); one from the top may climb one
    let up = vec![".."; 1365].join("/");
    assert!(f.symlink(bottom, b"up", up.as_bytes(), 0).is_ok());
    assert!(f.symlink(top, b"up1", b"..", 0).is_ok());
    assert_eq!(
        f.symlink(top, b"up2", b"../..", 0),
        Err(FsError::Fs(Error::BadTarget))
    );
    // a directory cannot move into its own subtree: the walk from the bottom up to the top finds it (`Invalid`, not `Corrupt`)
    assert_eq!(
        f.rename(0, b"d", bottom, b"inside"),
        Err(FsError::Fs(Error::Invalid))
    );
    // a query from the top finds the file at the bottom, by a path of LEVELS - 1 components and the name
    let r = f.query(top, b"name", &Term::Eq(b"leaf"), None, 10).unwrap();
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].id, leaf);
    assert_eq!(r.hits[0].path.len(), 2 * (LEVELS as usize - 1) + 4);
    assert!(!r.more);
    // nothing is corrupt
    assert_eq!(check_fs(&mut f), Vec::<String>::new());
}
