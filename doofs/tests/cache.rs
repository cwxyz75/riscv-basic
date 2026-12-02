//! `fsd`'s page cache (T316, `doofs::cache`) against a fake of the kernel's pager and the real file system on a memory disk: a page supplied
//! once per request with the file's bytes, a mapping that reads what `read` reads after every write and resize, only the oldest pages dropped
//! to stay within the cap, a refused shrink that changes nothing, a page the kernel dropped asked for again. The random test keeps the rules
//! of the module's header after every step; mutation checks of it are in `docs/reference/TEST-TOOLS.md`.

use doofs::cache::{pages_for, Cache, OpError, PagerError, Pages, Source, OUT_OF_RANGE, PAGE};
use doofs::{Fs, NodeId, ROOT};
use fsfmt::{mkfs, mount, MemDevice};
use memfs::Limits;
use std::collections::{BTreeMap, BTreeSet};

const QUOTA: i32 = -15;
const TOO_BIG: i32 = -12;
/// The pages of every file's VMO.
const CAP_PAGES: u64 = 64;
const ERR: (i32, i32) = (QUOTA, TOO_BIG);

fn limits() -> Limits {
    Limits {
        max_nodes: 100_000,
        max_bytes: 1 << 30,
        max_file: 1 << 30,
        max_meta: 1 << 30,
    }
}

fn fs(blocks: u64) -> Fs<MemDevice> {
    let mut d = MemDevice::new(blocks);
    mkfs(&mut d, [9; 16], "cache").unwrap();
    Fs::open(mount(d).unwrap(), limits()).unwrap()
}

/// What the kernel does with a pager's VMO, by its rules: a page is there once supplied (a supply of a page already there is left as it is and
/// counted), a touch of a missing page is a request once however often it is made, a decommit drops pages. (A pager's VMO is not resizable.)
#[derive(Default)]
struct Kernel {
    vmos: BTreeMap<NodeId, Vmo>,
    pending: BTreeSet<(NodeId, u64)>,
    queue: Vec<(NodeId, u64)>,
    supplies: u64,
    wasted: u64,
    failed: Vec<(NodeId, u64, i32)>,
    refuse_decommit: bool,
}

#[derive(Default)]
struct Vmo {
    pages: u64,
    data: BTreeMap<u64, Vec<u8>>,
}

impl Pages for Kernel {
    fn create(&mut self, node: NodeId, pages: u64) -> Result<(), PagerError> {
        self.vmos.insert(
            node,
            Vmo {
                pages,
                data: BTreeMap::new(),
            },
        );
        Ok(())
    }
    fn supply(&mut self, node: NodeId, page: u64, data: &[u8]) -> Result<(), PagerError> {
        assert_eq!(data.len() as u64, PAGE);
        let v = self.vmos.get_mut(&node).unwrap();
        assert!(page < v.pages, "a supply inside the VMO");
        match v.data.entry(page) {
            std::collections::btree_map::Entry::Occupied(_) => self.wasted += 1,
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(data.to_vec());
            }
        }
        self.supplies += 1;
        self.pending.remove(&(node, page));
        Ok(())
    }
    fn fail(&mut self, node: NodeId, page: u64, status: i32) {
        self.pending.remove(&(node, page));
        self.failed.push((node, page, status));
    }
    fn decommit(&mut self, node: NodeId, page: u64, count: u64) -> Result<(), PagerError> {
        if self.refuse_decommit {
            return Err(PagerError(-1));
        }
        let v = self.vmos.get_mut(&node).unwrap();
        for p in page..page + count {
            v.data.remove(&p);
        }
        Ok(())
    }
}

impl Kernel {
    /// A reader touches `page`: its bytes if it is there, else a request (once) and `None`.
    fn touch(&mut self, node: NodeId, page: u64) -> Option<Vec<u8>> {
        let v = self.vmos.get(&node).unwrap();
        if let Some(d) = v.data.get(&page) {
            return Some(d.clone());
        }
        if self.pending.insert((node, page)) {
            self.queue.push((node, page));
        }
        None
    }
    /// The kernel drops a clean page without telling anyone (OD236).
    fn drop_page(&mut self, node: NodeId, page: u64) {
        if let Some(v) = self.vmos.get_mut(&node) {
            v.data.remove(&page);
        }
    }
}

/// A reader of `page`: touches, lets the cache serve what was asked, touches again.
fn read_page(
    c: &mut Cache,
    k: &mut Kernel,
    f: &mut Fs<MemDevice>,
    node: NodeId,
    page: u64,
) -> Option<Vec<u8>> {
    for _ in 0..3 {
        if let Some(d) = k.touch(node, page) {
            return Some(d);
        }
        for (n, p) in std::mem::take(&mut k.queue) {
            c.serve(k, f, n, p);
        }
        if k.failed.iter().any(|&(n, p, _)| (n, p) == (node, page)) {
            return None;
        }
    }
    None
}

/// What page `page` of a file holding `bytes` reads as: its bytes, zero padded.
fn expect(bytes: &[u8], page: u64) -> Vec<u8> {
    let mut v = vec![0u8; PAGE as usize];
    let from = (page * PAGE) as usize;
    if from < bytes.len() {
        let n = (bytes.len() - from).min(PAGE as usize);
        v[..n].copy_from_slice(&bytes[from..from + n]);
    }
    v
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed))
        .collect()
}

fn setup(len: usize) -> (Fs<MemDevice>, NodeId, Vec<u8>) {
    let mut f = fs(2000);
    let id = f.create_file(ROOT, b"f").unwrap();
    let data = pattern(len, 3);
    f.write(id, 0, &data).unwrap();
    (f, id, data)
}

#[test]
fn a_page_is_supplied_once_per_request_with_the_files_bytes() {
    let (mut f, id, data) = setup(10_000);
    let mut k = Kernel::default();
    let mut c = Cache::new(100, 10, CAP_PAGES);
    c.open(&mut k, id, 10_000, ERR).unwrap();
    assert_eq!(c.pages(id), Some(3), "the length rounded up");
    for page in 0..3 {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page))
        );
    }
    assert_eq!(k.supplies, 3);
    // asking again is a hit: no new supply, no request
    for page in 0..3 {
        assert_eq!(k.touch(id, page), Some(expect(&data, page)));
    }
    assert!(k.queue.is_empty());
    assert_eq!((k.supplies, k.wasted), (3, 0));
    assert_eq!(c.stats().requests, 3);
    assert_eq!(c.held(id), vec![0, 1, 2]);
    // the last page is zero past the end of the file
    assert!(k.touch(id, 2).unwrap()[10_000 - 2 * 4096..]
        .iter()
        .all(|&b| b == 0));
}

#[test]
fn many_readers_of_a_page_make_one_request() {
    let (mut f, id, _) = setup(4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(8, 4, CAP_PAGES);
    c.open(&mut k, id, 4096, ERR).unwrap();
    for _ in 0..5 {
        assert_eq!(k.touch(id, 0), None);
    }
    assert_eq!(k.queue.len(), 1, "the kernel asks once");
    for (n, p) in std::mem::take(&mut k.queue) {
        c.serve(&mut k, &mut f, n, p);
    }
    assert_eq!((k.supplies, k.wasted), (1, 0));
}

#[test]
fn an_empty_file_has_no_page_until_it_has_bytes() {
    let mut f = fs(100);
    let id = f.create_file(ROOT, b"e").unwrap();
    let mut k = Kernel::default();
    let mut c = Cache::new(8, 4, CAP_PAGES);
    c.open(&mut k, id, 0, ERR).unwrap();
    assert_eq!(
        k.vmos[&id].pages, CAP_PAGES,
        "the VMO is as big as a file can be"
    );
    assert_eq!(c.pages(id), Some(0));
    // a touch of page 0 of an empty file is a fault (a PAGER fault in the toucher), not a page of zeros
    assert_eq!(read_page(&mut c, &mut k, &mut f, id, 0), None);
    assert_eq!(k.failed, vec![(id, 0, OUT_OF_RANGE)]);
    // the file gains bytes: the page is there
    assert_eq!(c.write(&mut k, &mut f, id, 0, b"hello"), Ok(5));
    assert_eq!(c.pages(id), Some(1));
    k.failed.clear();
    let p = read_page(&mut c, &mut k, &mut f, id, 0).unwrap();
    assert_eq!(&p[..5], b"hello");
    assert!(p[5..].iter().all(|&b| b == 0));
}

#[test]
fn a_read_after_a_write_sees_the_new_bytes_through_the_mapping() {
    let (mut f, id, mut data) = setup(12_000);
    let mut k = Kernel::default();
    let mut c = Cache::new(100, 10, CAP_PAGES);
    c.open(&mut k, id, 12_000, ERR).unwrap();
    for page in 0..3 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    // a write across the pages 0 and 1, inside the file
    let w = vec![0xee; 5000];
    assert_eq!(c.write(&mut k, &mut f, id, 3000, &w), Ok(5000));
    data[3000..8000].copy_from_slice(&w);
    assert_eq!(
        c.held(id),
        vec![2],
        "the pages it touched were dropped, the others stay"
    );
    for page in 0..3 {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page))
        );
    }
    assert_eq!(
        f.read(id, 0, 1 << 20).unwrap(),
        data,
        "and the file says the same"
    );
    // a write that grows the file: the VMO grows with it and the old last page is rewritten
    let tail = vec![0x11; 9000];
    assert_eq!(c.write(&mut k, &mut f, id, 11_000, &tail), Ok(9000));
    data.resize(11_000, 0);
    data.extend_from_slice(&tail);
    assert_eq!(c.pages(id), Some(pages_for(data.len() as u64)));
    for page in 0..pages_for(data.len() as u64) {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page)),
            "page {page}"
        );
    }
    // a write past the end leaves a gap of zeros that the cache shows as zeros
    assert_eq!(c.write(&mut k, &mut f, id, 30_000, b"z"), Ok(1));
    data.resize(30_000, 0);
    data.push(b'z');
    for page in 0..pages_for(data.len() as u64) {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page)),
            "page {page}"
        );
    }
    assert_eq!(k.wasted, 0, "no page was supplied twice");
}

#[test]
fn a_write_drops_exactly_the_pages_it_touches() {
    let (mut f, id, _) = setup(5 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(100, 10, CAP_PAGES);
    c.open(&mut k, id, 5 * 4096, ERR).unwrap();
    for page in 0..5 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    // a whole page, aligned: its neighbours stay
    assert_eq!(c.write(&mut k, &mut f, id, 4096, &[1; 4096]), Ok(4096));
    assert_eq!(c.held(id), vec![0, 2, 3, 4]);
    // one byte on each side of a page boundary: both pages go
    assert_eq!(c.write(&mut k, &mut f, id, 3 * 4096 - 1, &[2; 2]), Ok(2));
    assert_eq!(c.held(id), vec![0, 4]);
    // the last byte of a page: just that page
    for page in 0..5 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    assert_eq!(c.write(&mut k, &mut f, id, 2 * 4096 - 1, &[3]), Ok(1));
    assert_eq!(c.held(id), vec![0, 2, 3, 4]);
}

#[test]
fn a_shrink_inside_a_page_drops_its_tail_and_a_growth_reads_zeros() {
    let (mut f, id, mut data) = setup(10_000);
    let mut k = Kernel::default();
    let mut c = Cache::new(100, 10, CAP_PAGES);
    c.open(&mut k, id, 10_000, ERR).unwrap();
    for page in 0..3 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    assert_eq!(c.set_size(&mut k, &mut f, id, 5000), Ok(()));
    data.truncate(5000);
    assert_eq!(c.pages(id), Some(2));
    assert_eq!(
        c.held(id),
        vec![0],
        "the page that held the tail was dropped with the pages past it"
    );
    assert_eq!(
        read_page(&mut c, &mut k, &mut f, id, 1),
        Some(expect(&data, 1))
    );
    // a touch past the new end is a fault
    assert_eq!(read_page(&mut c, &mut k, &mut f, id, 2), None);
    assert_eq!(k.failed, vec![(id, 2, OUT_OF_RANGE)]);
    k.failed.clear();
    // growing again: the part that was cut reads as zeros, not as what was there
    assert_eq!(c.set_size(&mut k, &mut f, id, 9000), Ok(()));
    data.resize(9000, 0);
    for page in 0..3 {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page)),
            "page {page}"
        );
    }
    // to nothing: no pages, and a touch is a fault
    assert_eq!(c.set_size(&mut k, &mut f, id, 0), Ok(()));
    assert_eq!(c.held(id), Vec::<u64>::new());
    assert_eq!(read_page(&mut c, &mut k, &mut f, id, 0), None);
}

#[test]
fn the_vmo_never_changes_size_whatever_the_file_does() {
    let (mut f, id, _) = setup(10_000);
    let mut k = Kernel::default();
    let mut c = Cache::new(100, 10, CAP_PAGES);
    c.open(&mut k, id, 10_000, ERR).unwrap();
    for (len, pages) in [
        (100u64, 1u64),
        (20_000, 5),
        (0, 0),
        (CAP_PAGES * PAGE, CAP_PAGES),
    ] {
        assert_eq!(c.set_size(&mut k, &mut f, id, len), Ok(()));
        assert_eq!(c.pages(id), Some(pages));
        assert_eq!(k.vmos[&id].pages, CAP_PAGES);
    }
    // a file longer than a VMO can be has none
    let big = f.create_file(ROOT, b"big").unwrap();
    f.set_size(big, (CAP_PAGES + 1) * PAGE).unwrap();
    assert_eq!(
        c.open(&mut k, big, (CAP_PAGES + 1) * PAGE, ERR),
        Err(PagerError(TOO_BIG))
    );
    assert!(!c.has(big));
}

#[test]
fn a_write_the_file_system_refuses_changes_nothing() {
    let mut f = fs(100); // a small disk
    let id = f.create_file(ROOT, b"f").unwrap();
    f.write(id, 0, &[1; 100]).unwrap();
    let mut k = Kernel::default();
    let mut c = Cache::new(100, 10, CAP_PAGES);
    c.open(&mut k, id, 100, ERR).unwrap();
    read_page(&mut c, &mut k, &mut f, id, 0).unwrap();
    // far more than the disk holds
    let r = c.write(&mut k, &mut f, id, 0, &vec![2u8; 1 << 20]);
    assert!(matches!(r, Err(OpError::Fs(_))), "{r:?}");
    assert_eq!(f.size(id), Ok(100));
    assert_eq!(c.pages(id), Some(1));
    assert_eq!(c.held(id), vec![0], "the page is still the file's");
    assert_eq!(
        read_page(&mut c, &mut k, &mut f, id, 0),
        Some(expect(&[1; 100], 0))
    );
}

#[test]
fn only_the_oldest_pages_are_dropped_to_stay_within_the_cap() {
    let (mut f, id, data) = setup(40 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(5, 10, CAP_PAGES);
    c.open(&mut k, id, 40 * 4096, ERR).unwrap();
    for page in 0..40 {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page))
        );
        assert!(c.resident() <= 5, "within the cap after every request");
        let resident: usize = k.vmos[&id].data.len();
        assert!(resident <= 5, "and so is the kernel's count: {resident}");
    }
    assert_eq!(c.held(id), vec![35, 36, 37, 38, 39], "the newest five stay");
    assert_eq!(c.stats().evictions, 35);
    // reading it all again is served again, within the cap again
    for page in 0..40 {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page))
        );
        assert!(c.resident() <= 5);
    }
    assert_eq!(k.wasted, 0);
}

#[test]
fn the_cap_is_shared_by_every_file() {
    let mut f = fs(2000);
    let mut k = Kernel::default();
    let mut c = Cache::new(6, 10, CAP_PAGES);
    let mut files = Vec::new();
    for (i, name) in [&b"a"[..], b"b", b"c"].iter().enumerate() {
        let id = f.create_file(ROOT, name).unwrap();
        let d = pattern(5 * 4096, i as u8);
        f.write(id, 0, &d).unwrap();
        c.open(&mut k, id, d.len() as u64, ERR).unwrap();
        files.push((id, d));
    }
    for round in 0..3 {
        for (id, d) in &files {
            for page in 0..5 {
                assert_eq!(
                    read_page(&mut c, &mut k, &mut f, *id, page),
                    Some(expect(d, page)),
                    "round {round}"
                );
                let total: usize = k.vmos.values().map(|v| v.data.len()).sum();
                assert!(total <= 6, "{total} pages for a cap of 6");
            }
        }
    }
}

#[test]
fn a_page_the_kernel_dropped_is_asked_for_again_and_supplied_again() {
    let (mut f, id, data) = setup(8192);
    let mut k = Kernel::default();
    let mut c = Cache::new(10, 10, CAP_PAGES);
    c.open(&mut k, id, 8192, ERR).unwrap();
    read_page(&mut c, &mut k, &mut f, id, 0).unwrap();
    k.drop_page(id, 0); // under pressure the kernel drops it (OD236)
    assert_eq!(
        c.held(id),
        vec![0],
        "the table still lists it: it is a superset"
    );
    assert_eq!(
        read_page(&mut c, &mut k, &mut f, id, 0),
        Some(expect(&data, 0))
    );
    assert_eq!((k.supplies, k.wasted), (2, 0));
    assert_eq!(c.resident(), 1, "and it is counted once");
    // a write finds it listed and drops it, kernel or no kernel
    k.drop_page(id, 0);
    assert_eq!(c.write(&mut k, &mut f, id, 0, b"new"), Ok(3));
    assert_eq!(c.held(id), Vec::<u64>::new());
}

#[test]
fn the_files_with_a_vmo_are_limited() {
    let mut f = fs(200);
    let mut k = Kernel::default();
    let mut c = Cache::new(8, 2, CAP_PAGES);
    let ids: Vec<_> = (0..3u8)
        .map(|i| f.create_file(ROOT, &[b'a' + i]).unwrap())
        .collect();
    assert_eq!(c.open(&mut k, ids[0], 0, ERR), Ok(()));
    assert_eq!(c.open(&mut k, ids[1], 0, ERR), Ok(()));
    assert_eq!(
        c.open(&mut k, ids[0], 0, ERR),
        Ok(()),
        "again is not a new one"
    );
    assert_eq!(c.open(&mut k, ids[2], 0, ERR), Err(PagerError(QUOTA)));
    assert!(
        !c.has(ids[2]) && !k.vmos.contains_key(&ids[2]),
        "and nothing was made"
    );
}

#[test]
fn a_request_past_the_vmo_or_a_file_that_cannot_be_read_fails_its_waiters() {
    let (mut f, id, _) = setup(4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(8, 2, CAP_PAGES);
    c.open(&mut k, id, 4096, ERR).unwrap();
    c.serve(&mut k, &mut f, id, 5);
    assert_eq!(k.failed, vec![(id, 5, OUT_OF_RANGE)]);
    // a source that fails
    struct Bad;
    impl Source for Bad {
        fn read(&mut self, _: NodeId, _: u64, _: usize) -> Result<Vec<u8>, i32> {
            Err(-114)
        }
    }
    c.serve(&mut k, &mut Bad, id, 0);
    assert_eq!(k.failed[1], (id, 0, -114));
    assert_eq!(c.held(id), Vec::<u64>::new(), "nothing was supplied");
}

/// A small generator (no dependencies): the test is the same on every run.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Every page the kernel holds is listed by the table, and is the file's bytes now (the cache is clean); the table is within the cap; the VMO is
/// the capacity and no page is held past the end of the file; nothing was supplied that was already there.
fn check(c: &Cache, k: &Kernel, refs: &BTreeMap<NodeId, Vec<u8>>, ctx: &str) {
    let mut resident = 0;
    for (&node, v) in &k.vmos {
        let listed = c.held(node);
        for (&p, d) in &v.data {
            assert!(
                listed.contains(&p),
                "{ctx}: node {node} page {p} is in the kernel and not in the table"
            );
            assert_eq!(
                d,
                &expect(&refs[&node], p),
                "{ctx}: node {node} page {p} is not what the file holds"
            );
        }
        assert_eq!(v.pages, CAP_PAGES, "{ctx}: the VMO never changes size");
        assert_eq!(
            c.pages(node),
            Some(pages_for(refs[&node].len() as u64)),
            "{ctx}: the table's pages are the file's"
        );
        assert!(
            v.data
                .keys()
                .all(|&p| p < pages_for(refs[&node].len() as u64)),
            "{ctx}: a page past the end of the file is in the kernel"
        );
        resident += listed.len();
    }
    assert_eq!(c.resident(), resident, "{ctx}: the count is the table's");
    assert!(c.resident() <= c.cap(), "{ctx}: over the cap");
    assert_eq!(
        k.wasted, 0,
        "{ctx}: a page was supplied that was already there"
    );
}

#[test]
fn random_operations_keep_the_cache_a_clean_copy_of_the_file() {
    for seed in 1..=40u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut f = fs(3000);
        let mut k = Kernel::default();
        let cap = 3 + rng.below(8) as usize;
        let mut c = Cache::new(cap, 8, CAP_PAGES);
        let mut refs: BTreeMap<NodeId, Vec<u8>> = BTreeMap::new();
        let mut nodes = Vec::new();
        for i in 0..3u8 {
            let id = f.create_file(ROOT, &[b'a' + i]).unwrap();
            let d = pattern(rng.below(20_000) as usize, i);
            f.write(id, 0, &d).unwrap();
            refs.insert(id, d);
            nodes.push(id);
        }
        for step in 0..300 {
            let node = nodes[rng.below(3) as usize];
            let len = refs[&node].len() as u64;
            let ctx = format!("seed {seed} step {step}");
            match rng.below(10) {
                0 | 1 => {
                    // a write, in or past the file
                    let off = rng.below(len + 6000);
                    let n = 1 + rng.below(9000) as usize;
                    let d = pattern(n, step as u8);
                    assert_eq!(c.write(&mut k, &mut f, node, off, &d), Ok(n), "{ctx}");
                    let r = refs.get_mut(&node).unwrap();
                    if r.len() < off as usize + n {
                        r.resize(off as usize + n, 0);
                    }
                    r[off as usize..off as usize + n].copy_from_slice(&d);
                }
                2 => {
                    let size = rng.below(30_000);
                    assert_eq!(c.set_size(&mut k, &mut f, node, size), Ok(()), "{ctx}");
                    refs.get_mut(&node).unwrap().resize(size as usize, 0);
                }
                3..=6 => {
                    if c.has(node) {
                        // (a page or two past the end too: a fault)
                        let have = pages_for(refs[&node].len() as u64);
                        let page = rng.below(have + 2);
                        k.failed.clear();
                        let got = read_page(&mut c, &mut k, &mut f, node, page);
                        if page < have {
                            assert_eq!(got, Some(expect(&refs[&node], page)), "{ctx}: page {page}");
                        } else {
                            assert_eq!(got, None, "{ctx}: page {page} is past the end");
                            assert_eq!(k.failed, vec![(node, page, OUT_OF_RANGE)], "{ctx}");
                        }
                    }
                }
                7 => {
                    // the kernel reclaims a page of its own accord
                    if let Some(v) = k.vmos.get(&node) {
                        if let Some(&p) = v.data.keys().nth(rng.below(v.data.len() as u64) as usize)
                        {
                            k.drop_page(node, p);
                        }
                    }
                }
                8 if !c.has(node) => c.open(&mut k, node, len, ERR).unwrap(),
                _ => {}
            }
            check(&c, &k, &refs, &ctx);
        }
        // the file and the reference agree at the end, and the file system is whole
        for (&node, r) in &refs {
            assert_eq!(&f.read(node, 0, 1 << 20).unwrap(), r, "seed {seed}");
        }
        assert_eq!(
            doofs::fsck::check_fs(&mut f),
            Vec::<String>::new(),
            "seed {seed}"
        );
    }
}

#[test]
fn a_failed_invalidation_is_reported_and_leaves_the_page_listed() {
    let (mut f, id, _) = setup(4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(8, 2, CAP_PAGES);
    c.open(&mut k, id, 4096, ERR).unwrap();
    read_page(&mut c, &mut k, &mut f, id, 0).unwrap();
    k.refuse_decommit = true;
    let r = c.write(&mut k, &mut f, id, 0, b"x");
    assert_eq!(r, Err(OpError::Pager(PagerError(-1))));
    assert_eq!(
        c.held(id),
        vec![0],
        "still listed, so a later write drops it"
    );
    k.refuse_decommit = false;
    assert_eq!(c.write(&mut k, &mut f, id, 1, b"y"), Ok(1));
    assert_eq!(c.held(id), Vec::<u64>::new());
}
