//! A query builds each hit's path in the caller's buffer: a path too long for it matters only if it is a hit's.

use doofs::{Error, Fs, FsError, HitSink, Limits, Term, ROOT};
use fsfmt::{mkfs, mount, MemDevice};

struct Names(Vec<String>);

impl HitSink for Names {
    fn hit(&mut self, _: u64, _: &[u8], path: &[u8]) -> bool {
        self.0.push(String::from_utf8_lossy(path).into_owned());
        true
    }
}

/// `mine/aa`, and `zz-far` under four directories of 100 bytes in `other`.
fn world() -> (Fs<MemDevice>, u64, u64) {
    let mut dev = MemDevice::new(600);
    mkfs(&mut dev, *b"query-path-uuid!", "q").unwrap();
    let mut fs = Fs::open(mount(dev).unwrap(), Limits::default()).unwrap();
    let mine = fs.mkdir(ROOT, b"mine").unwrap();
    fs.create_file(mine, b"aa").unwrap();
    let other = fs.mkdir(ROOT, b"other").unwrap();
    let mut at = other;
    for _ in 0..4 {
        at = fs.mkdir(at, &[b'd'; 100]).unwrap();
    }
    fs.create_file(at, b"zz-far").unwrap();
    (fs, mine, other)
}

fn run(
    fs: &mut Fs<MemDevice>,
    dir: u64,
    after: Option<(&[u8], u64)>,
) -> Result<(Vec<String>, bool), FsError> {
    // (room for every directory of the chain, not for `zz-far`)
    let mut path = [0u8; 412];
    let mut names = Names(Vec::new());
    let all = Term::Range { lo: None, hi: None };
    let end = fs.query_visit(dir, b"name", &all, after, 1000, &mut path, &mut names)?;
    Ok((names.0, end.more))
}

#[test]
fn a_long_path_outside_the_queried_directory_is_passed_over() {
    let (mut fs, mine, _) = world();
    assert_eq!(
        run(&mut fs, mine, None),
        Ok((vec!["aa".to_string()], false))
    );
}

#[test]
fn a_hit_too_long_for_the_buffer_ends_the_page_and_is_too_big_at_the_head_of_one() {
    let (mut fs, _, _) = world();
    // (everything below the root: the last by name is the long one)
    let (names, more) = run(&mut fs, ROOT, None).expect("the hits before it are a page");
    assert!(more && !names.is_empty(), "{names:?}");
    let last = names
        .last()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let id = fs.walk(ROOT, &[b"other"]).unwrap();
    assert_eq!(last, "other");
    assert_eq!(
        run(&mut fs, ROOT, Some((last.as_bytes(), id))),
        Err(FsError::Fs(Error::TooBig))
    );
}
