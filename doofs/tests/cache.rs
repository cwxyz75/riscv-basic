//! `fsd`'s page cache (T316, T317; `doofs::cache`) against a fake of the kernel's pager and the real file system on a memory disk: a page supplied
//! once per request with the file's bytes, a mapping that reads what `read` reads after every write and resize, only the oldest clean pages dropped
//! to stay within the cap, a refused shrink that changes nothing, a page the kernel dropped asked for again; and the dirty pages of a shared writable
//! mapping: written back to the file (begin, read, `Fs::write`, done), written again when stored to meanwhile, kept (never dropped) until then, and
//! never lost to a protocol write or a truncate. The random test keeps the rules of the module's header after every step; mutation checks of it are
//! in `docs/reference/TEST-TOOLS.md`.

use doofs::cache::{
    Cache, Cleaned, DirtyList, OpError, PagerError, Pages, Served, Source, KEPT, OUT_OF_RANGE,
    PAGE, PENDING,
};
use doofs::grants::{status, Answer, Grants, Step};
use doofs::{Fs, NodeId, ROOT};
use fsfmt::{mkfs, mount, MemDevice};
use memfs::Limits;
use std::collections::{BTreeMap, BTreeSet};

const QUOTA: i32 = -15;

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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum St {
    Clean,
    Dirty,
    Transit,
}

/// What the kernel does with a file VMO a pager made with `TRAP_DIRTY` (STR3, STR4), by its rules: a page is there once supplied (a supply of a page already there is left as it is and counted), a touch
/// of a missing page below the content size is a request once however often it is made, a page goes dirty only if it is granted (the grant is spent), a writeback's begin puts dirty pages in transit and
/// its done makes the ones still in transit clean, a decommit drops the clean pages and keeps the others (answering `KEPT`), `pager_revoke` takes back the grants that are not spent, and a cut of the
/// content size drops what is past the new end.
#[derive(Default)]
pub struct Kernel {
    pub vmos: BTreeMap<NodeId, Vmo>,
    pub pending: BTreeSet<(NodeId, u64)>,
    pub queue: Vec<(NodeId, u64)>,
    pub supplies: u64,
    pub wasted: u64,
    pub failed: Vec<(NodeId, u64, i32)>,
    pub refuse_decommit: bool,
    pub decommits: u64,
    /// The next supplies the job refuses, each with this status (nothing moves).
    pub refuse_supplies: Vec<i32>,
    /// The time the kernel says the file was last changed.
    pub clock: u64,
    /// Pages of each done that a writer is still said to pay for.
    pub unpaid: u64,
    /// The calls made, in order, for the tests that look at them.
    pub log: Vec<String>,
    /// `pager_fail_grant`s: (node, page, count, status).
    pub grant_failures: Vec<(NodeId, u64, u64, i32)>,
    pub begins: u64,
    pub fails: u64,
    pub revokes: u64,
    /// The next writeback's `read_page` fails.
    pub refuse_reads: bool,
}

#[derive(Default)]
pub struct Vmo {
    pub content: u64,
    pub modified: u64,
    pub data: BTreeMap<u64, Vec<u8>>,
    pub state: BTreeMap<u64, St>,
    pub granted: BTreeSet<u64>,
}

impl Kernel {
    /// A reader touches `page`: its bytes if it is there (or a hole's zeros), else a request (once) and `None`.
    pub fn touch(&mut self, node: NodeId, page: u64) -> Option<Vec<u8>> {
        let v = self.vmos.get(&node).unwrap();
        if let Some(d) = v.data.get(&page) {
            return Some(d.clone());
        }
        if self.pending.insert((node, page)) {
            self.queue.push((node, page));
        }
        None
    }
    /// The kernel drops a clean page without telling anyone (OD236). A dirty page is never dropped.
    pub fn drop_page(&mut self, node: NodeId, page: u64) {
        if let Some(v) = self.vmos.get_mut(&node) {
            if v.state.get(&page) == Some(&St::Clean) {
                v.data.remove(&page);
                v.state.remove(&page);
            }
        }
    }
    /// A stream write of `bytes` at `offset`: every page it touches must be granted (the caller asked the server first), the content size grows with it, and the pages are dirty. Pages not there are
    /// zeros (a hole, or the kernel's zeros) with the bytes put in. Returns `false` (nothing written) if a page lacks leave.
    pub fn write(&mut self, node: NodeId, offset: u64, bytes: &[u8]) -> bool {
        let v = self.vmos.get_mut(&node).unwrap();
        let (first, last) = (offset / PAGE, (offset + bytes.len() as u64).div_ceil(PAGE));
        if (first..last).any(|p| !v.granted.contains(&p) && v.state.get(&p) != Some(&St::Dirty)) {
            return false;
        }
        for p in first..last {
            let page = v.data.entry(p).or_insert_with(|| vec![0u8; PAGE as usize]);
            let (lo, hi) = (
                (p * PAGE).max(offset),
                ((p + 1) * PAGE).min(offset + bytes.len() as u64),
            );
            page[(lo - p * PAGE) as usize..(hi - p * PAGE) as usize]
                .copy_from_slice(&bytes[(lo - offset) as usize..(hi - offset) as usize]);
            v.state.insert(p, St::Dirty);
            v.granted.remove(&p);
        }
        v.content = v.content.max(offset + bytes.len() as u64);
        v.modified = self.clock;
        true
    }
    pub fn state(&self, node: NodeId, page: u64) -> Option<St> {
        self.vmos[&node].state.get(&page).copied()
    }
    pub fn dirty_pages(&self, node: NodeId) -> Vec<u64> {
        self.vmos
            .get(&node)
            .into_iter()
            .flat_map(|v| v.state.iter())
            .filter(|(_, &s)| s != St::Clean)
            .map(|(&p, _)| p)
            .collect()
    }
    pub fn granted(&self, node: NodeId) -> usize {
        self.vmos[&node].granted.len()
    }
}

impl Pages for Kernel {
    fn create(&mut self, node: NodeId, bytes: u64) -> Result<(), PagerError> {
        self.vmos.insert(
            node,
            Vmo {
                content: bytes,
                ..Vmo::default()
            },
        );
        Ok(())
    }
    fn set_content_size(&mut self, node: NodeId, bytes: u64) -> Result<(), PagerError> {
        let v = self.vmos.get_mut(&node).unwrap();
        let end = bytes.div_ceil(PAGE);
        v.content = bytes;
        v.data.retain(|&p, _| p < end);
        v.state.retain(|&p, _| p < end);
        v.granted.retain(|&p| p < end);
        // (the bytes of the page that holds the new end, past it, are zeros)
        if !bytes.is_multiple_of(PAGE) {
            if let Some(d) = v.data.get_mut(&(bytes / PAGE)) {
                for b in &mut d[(bytes % PAGE) as usize..] {
                    *b = 0;
                }
            }
        }
        Ok(())
    }
    fn supply(&mut self, node: NodeId, page: u64, data: &[u8]) -> Result<(), PagerError> {
        if !self.refuse_supplies.is_empty() {
            return Err(PagerError(self.refuse_supplies.remove(0)));
        }
        assert!(!data.is_empty() && (data.len() as u64).is_multiple_of(PAGE));
        let v = self.vmos.get_mut(&node).unwrap();
        for (page, data) in (page..).zip(data.chunks(PAGE as usize)) {
            match v.data.entry(page) {
                std::collections::btree_map::Entry::Occupied(_) => self.wasted += 1,
                std::collections::btree_map::Entry::Vacant(e) => {
                    e.insert(data.to_vec());
                    v.state.insert(page, St::Clean);
                }
            }
            self.supplies += 1;
            self.pending.remove(&(node, page));
        }
        Ok(())
    }
    fn fail(&mut self, node: NodeId, page: u64, status: i32) {
        self.pending.remove(&(node, page));
        self.failed.push((node, page, status));
    }
    fn decommit(&mut self, node: NodeId, page: u64, count: u64) -> Result<(), PagerError> {
        self.decommits += 1;
        if self.refuse_decommit {
            return Err(PagerError(-1));
        }
        let v = self.vmos.get_mut(&node).unwrap();
        let mut kept = false;
        for p in page..page + count {
            match v.state.get(&p) {
                Some(St::Dirty | St::Transit) => kept = true,
                _ => {
                    v.data.remove(&p);
                    v.state.remove(&p);
                }
            }
        }
        if kept {
            Err(PagerError(KEPT))
        } else {
            Ok(())
        }
    }
    fn dirty(&mut self, node: NodeId, page: u64, count: u64) -> Result<DirtyList, PagerError> {
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for p in page..page + count {
            if self.state(node, p) == Some(St::Dirty) {
                match runs.last_mut() {
                    Some((a, n)) if *a + *n == p => *n += 1,
                    _ => runs.push((p, 1)),
                }
            }
        }
        let v = &self.vmos[&node];
        Ok(DirtyList {
            content_size: v.content,
            modified_ns: v.modified,
            runs,
        })
    }
    fn writeback_begin(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        self.begins += 1;
        let v = self.vmos.get_mut(&node).unwrap();
        let mut n = 0;
        for p in page..page + count {
            if v.state.get(&p) == Some(&St::Dirty) {
                v.state.insert(p, St::Transit);
                n += 1;
            }
        }
        Ok(n)
    }
    fn writeback_done(
        &mut self,
        node: NodeId,
        page: u64,
        count: u64,
    ) -> Result<Cleaned, PagerError> {
        let v = self.vmos.get_mut(&node).unwrap();
        let mut n = 0;
        for p in page..page + count {
            if v.state.get(&p) == Some(&St::Transit) {
                v.state.insert(p, St::Clean);
                n += 1;
            }
        }
        Ok(Cleaned {
            clean: n,
            unpaid: self.unpaid.min(n),
        })
    }
    fn writeback_fail(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        self.fails += 1;
        let v = self.vmos.get_mut(&node).unwrap();
        let mut n = 0;
        for p in page..page + count {
            if v.state.get(&p) == Some(&St::Transit) {
                v.state.insert(p, St::Dirty);
                n += 1;
            }
        }
        Ok(n)
    }
    fn read_page(&mut self, node: NodeId, page: u64) -> Result<Vec<u8>, PagerError> {
        if self.refuse_reads {
            return Err(PagerError(-1));
        }
        let st = self.state(node, page);
        assert!(
            matches!(st, Some(St::Dirty | St::Transit)),
            "fsd reads only a page the kernel keeps, not page {page} ({st:?})"
        );
        Ok(self.vmos[&node].data[&page].clone())
    }
    fn grant(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        self.log.push(format!("grant {node} {page} {count}"));
        let v = self.vmos.get_mut(&node).unwrap();
        for p in page..page + count {
            if v.state.get(&p) != Some(&St::Dirty) {
                v.granted.insert(p);
            }
        }
        Ok(count * PAGE)
    }
    fn revoke(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        self.revokes += 1;
        let v = self.vmos.get_mut(&node).unwrap();
        let mut n = 0;
        for p in page..page + count {
            n += u64::from(v.granted.remove(&p));
        }
        Ok(n * PAGE)
    }
    fn fail_grant(&mut self, node: NodeId, page: u64, count: u64, status: i32) {
        self.grant_failures.push((node, page, count, status));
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

fn all(f: &mut Fs<MemDevice>, id: NodeId) -> Vec<u8> {
    f.read(id, 0, 1 << 24).unwrap()
}

#[test]
fn a_page_is_supplied_once_per_request_with_the_files_bytes() {
    let (mut f, id, data) = setup(10_000);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 10_000).unwrap();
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

/// IOL3: no count of files of the cache's own (it was 1024: the 1025th `open` was QUOTA). Two thousand files are each opened with a VMO and read, all held at once.
#[test]
fn the_cache_has_no_count_of_files() {
    const FILES: u64 = 2000;
    let mut f = fs(8000);
    let mut ids = Vec::new();
    for i in 0..FILES {
        let id = f.create_file(ROOT, format!("f{i}").as_bytes()).unwrap();
        f.write(id, 0, &pattern(100, i as u8)).unwrap();
        ids.push(id);
    }
    let mut k = Kernel::default();
    let mut c = Cache::new(None);
    for (i, &id) in ids.iter().enumerate() {
        c.open(&mut k, id, 100)
            .unwrap_or_else(|e| panic!("file {i} is refused: {e:?}"));
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, 0),
            Some(expect(&pattern(100, i as u8), 0)),
            "file {i}"
        );
    }
    assert_eq!(k.vmos.len() as u64, FILES, "every file has its VMO at once");
}

#[test]
fn many_readers_of_a_page_make_one_request() {
    let (mut f, id, _) = setup(4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(8));
    c.open(&mut k, id, 4096).unwrap();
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
    let mut c = Cache::new(Some(8));
    c.open(&mut k, id, 0).unwrap();
    assert_eq!(k.vmos[&id].content, 0);
    assert_eq!(c.pages(id), Some(0));
    // a touch of page 0 of an empty file is a fault (a PAGER fault in the toucher), not a page of zeros
    assert_eq!(read_page(&mut c, &mut k, &mut f, id, 0), None);
    assert_eq!(k.failed, vec![(id, 0, OUT_OF_RANGE)]);
    // the file gains bytes (a writeback of a stream write made them the file's): the page is there
    f.write(id, 0, b"hello").unwrap();
    c.grown(id, 5);
    k.vmos.get_mut(&id).unwrap().content = 5;
    assert_eq!(c.pages(id), Some(1));
    k.failed.clear();
    let p = read_page(&mut c, &mut k, &mut f, id, 0).unwrap();
    assert_eq!(&p[..5], b"hello");
    assert!(p[5..].iter().all(|&b| b == 0));
}

#[test]
fn only_the_oldest_pages_are_dropped_to_stay_within_the_cap() {
    let (mut f, id, data) = setup(40 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(5));
    c.open(&mut k, id, 40 * 4096).unwrap();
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
    let mut c = Cache::new(Some(6));
    let mut files = Vec::new();
    for (i, name) in [&b"a"[..], b"b", b"c"].iter().enumerate() {
        let id = f.create_file(ROOT, name).unwrap();
        let d = pattern(5 * 4096, i as u8);
        f.write(id, 0, &d).unwrap();
        c.open(&mut k, id, d.len() as u64).unwrap();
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
fn the_files_with_a_vmo_have_no_count_of_their_own() {
    let mut f = fs(200);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(8));
    let ids: Vec<_> = (0..40u32)
        .map(|i| f.create_file(ROOT, format!("f{i}").as_bytes()).unwrap())
        .collect();
    for &id in &ids {
        assert_eq!(c.open(&mut k, id, 0), Ok(()));
    }
    assert_eq!(c.files(), 40, "every one has its VMO");
    assert_eq!(c.open(&mut k, ids[0], 0), Ok(()), "again is not a new one");
    assert_eq!(c.files(), 40);
}

#[test]
fn a_request_past_the_vmo_or_a_file_that_cannot_be_read_fails_its_waiters() {
    let (mut f, id, _) = setup(4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(8));
    c.open(&mut k, id, 4096).unwrap();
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

// ---- SIO3: runs, read-ahead, bytes on their way ----

#[test]
fn a_file_read_in_order_is_supplied_ahead_in_runs() {
    let (mut f, id, data) = setup(100 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(256)).with_read_ahead(16);
    c.open(&mut k, id, data.len() as u64).unwrap();
    c.serve(&mut k, &mut f, id, 0);
    assert_eq!(c.held(id), vec![0], "the first page is not yet a sequence");
    c.serve(&mut k, &mut f, id, 1);
    assert_eq!(c.held(id), (0..17).collect::<Vec<_>>());
    // the next request is past the run: ahead again, stopping at the end of the file
    c.serve(&mut k, &mut f, id, 17);
    assert_eq!(c.resident(), 33);
    // out of order: just what was asked
    c.serve(&mut k, &mut f, id, 90);
    assert_eq!(c.resident(), 34);
    // a request for a range is one run of all of it, whatever the read-ahead
    c.serve_run(&mut k, &mut f, id, 40, 3);
    assert!([40, 41, 42].iter().all(|p| c.held(id).contains(p)));
    // the pages of a range past the end of the file fail
    c.serve_run(&mut k, &mut f, id, 98, 4);
    assert_eq!(
        k.failed,
        vec![(id, 100, OUT_OF_RANGE), (id, 101, OUT_OF_RANGE)]
    );
    for page in c.held(id) {
        assert_eq!(k.touch(id, page), Some(expect(&data, page)));
    }
    assert_eq!(k.wasted, 0);
}

#[test]
fn a_failure_ahead_of_what_was_asked_fails_nothing_that_was_asked() {
    let (mut f, id, data) = setup(40 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(256)).with_read_ahead(16);
    c.open(&mut k, id, data.len() as u64).unwrap();
    /// Reads of more than one page fail.
    struct OnePage<'a>(&'a mut Fs<MemDevice>);
    impl Source for OnePage<'_> {
        fn read(&mut self, n: NodeId, at: u64, len: usize) -> Result<Vec<u8>, i32> {
            if len > 4096 {
                return Err(-5);
            }
            Source::read(self.0, n, at, len)
        }
    }
    c.serve(&mut k, &mut OnePage(&mut f), id, 0);
    c.serve(&mut k, &mut OnePage(&mut f), id, 1);
    assert!(k.failed.is_empty(), "{:?}", k.failed);
    assert_eq!(c.held(id), vec![0, 1]);
}

#[test]
fn a_request_whose_bytes_are_on_their_way_is_neither_supplied_nor_failed() {
    let (mut f, id, _) = setup(4 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(8));
    c.open(&mut k, id, 4 * 4096).unwrap();
    struct NotYet;
    impl Source for NotYet {
        fn read(&mut self, _: NodeId, _: u64, _: usize) -> Result<Vec<u8>, i32> {
            Err(PENDING)
        }
    }
    assert_eq!(c.serve(&mut k, &mut NotYet, id, 0), Served::Pending);
    assert!(k.failed.is_empty() && k.supplies == 0 && c.resident() == 0);
    assert_eq!(c.serve(&mut k, &mut f, id, 0), Served::Done);
    assert_eq!(k.supplies, 1);
}

// ---- T317: dirty pages ----

// ------------------------------------------------------------------------------------------------ IOL3: no cap, a refused supply, the files that may be dirty

/// Serve `pages` pages of `node` from page 0, in runs of one supply.
fn fill(c: &mut Cache, k: &mut Kernel, f: &mut Fs<MemDevice>, node: NodeId, pages: u64) {
    let mut at = 0;
    while at < pages {
        let n = (pages - at).min(32);
        assert_eq!(c.serve_run(k, f, node, at, n), Served::Done);
        at += n;
    }
}

/// A file of `pages` pages (a hole: the cache reads zeros).
fn sparse(f: &mut Fs<MemDevice>, name: &str, pages: u64) -> NodeId {
    let id = f.create_file(ROOT, name.as_bytes()).unwrap();
    f.set_size(id, pages * PAGE).unwrap();
    id
}

const NO_MEMORY: i32 = -5;

#[test]
fn with_no_cap_nothing_is_dropped_by_the_cache_itself() {
    let mut f = fs(400);
    let mut k = Kernel::default();
    let mut c = Cache::new(None);
    let id = sparse(&mut f, "a", 300);
    c.open(&mut k, id, 300 * PAGE).unwrap();
    fill(&mut c, &mut k, &mut f, id, 300);
    assert_eq!((c.resident(), c.cap(), c.over_cap()), (300, None, false));
    assert_eq!(c.stats().evictions, 0);
    assert_eq!(k.decommits, 0);
}

#[test]
fn a_refused_supply_drops_the_oldest_clean_page_and_is_served() {
    for status in [QUOTA, NO_MEMORY] {
        let mut f = fs(400);
        let mut k = Kernel::default();
        let mut c = Cache::new(None);
        let (a, b) = (sparse(&mut f, "a", 8), sparse(&mut f, "b", 8));
        c.open(&mut k, a, 8 * PAGE).unwrap();
        c.open(&mut k, b, 8 * PAGE).unwrap();
        fill(&mut c, &mut k, &mut f, a, 8);
        fill(&mut c, &mut k, &mut f, b, 2);
        assert_eq!(c.resident(), 10);
        // the job refuses the next supply once
        k.refuse_supplies = vec![status];
        assert_eq!(c.serve(&mut k, &mut f, b, 5), Served::Done);
        assert!(
            k.failed.is_empty(),
            "the request was served, not failed ({status})"
        );
        assert!(k.vmos[&b].data.contains_key(&5), "the page is there");
        assert!(
            !k.vmos[&a].data.contains_key(&0),
            "the oldest clean page went"
        );
        assert_eq!(c.held(a), (1..8).collect::<Vec<_>>());
        assert_eq!(c.resident(), 10, "one out, one in");
        // a refusal that comes again is a failure: one retry, no loop
        k.refuse_supplies = vec![status, status];
        assert_eq!(c.serve(&mut k, &mut f, b, 6), Served::Done);
        assert_eq!(
            k.failed,
            vec![(b, 6, status)],
            "the second refusal fails the page"
        );
        assert!(
            k.refuse_supplies.is_empty(),
            "two supplies were made, no more"
        );
    }
}

#[test]
fn a_refused_read_ahead_run_is_served_without_its_ahead_and_drops_nothing() {
    let mut f = fs(400);
    let mut k = Kernel::default();
    let mut c = Cache::new(None).with_read_ahead(16);
    let id = sparse(&mut f, "a", 40);
    c.open(&mut k, id, 40 * PAGE).unwrap();
    assert_eq!(c.serve(&mut k, &mut f, id, 0), Served::Done);
    // page 1 goes on from page 0: a run of 17 pages; the job refuses it, and the page asked for alone is supplied
    k.refuse_supplies = vec![QUOTA];
    assert_eq!(c.serve(&mut k, &mut f, id, 1), Served::Done);
    assert!(k.failed.is_empty(), "served");
    assert_eq!(c.held(id), vec![0, 1], "the page asked for, and none ahead");
    assert_eq!(
        c.stats().evictions,
        0,
        "nothing was dropped for a read ahead"
    );
}

// ------------------------------------------------------------------------------------------------ STR10: grants, writeback in runs, the budget

fn file(f: &mut Fs<MemDevice>, name: &str) -> NodeId {
    f.create_file(ROOT, name.as_bytes()).unwrap()
}

/// A stream write of `len` bytes at `offset` the way the kernel does it: the pages lacking leave ask the server first (a request with 0), then the bytes go in.
fn app_write(
    g: &mut Grants,
    k: &mut Kernel,
    c: &mut Cache,
    f: &mut Fs<MemDevice>,
    node: NodeId,
    offset: u64,
    bytes: &[u8],
) -> Result<(), i32> {
    for _ in 0..8 {
        if k.write(node, offset, bytes) {
            return Ok(());
        }
        let v = &k.vmos[&node];
        let first = (offset / PAGE..(offset + bytes.len() as u64).div_ceil(PAGE))
            .find(|p| !v.granted.contains(p) && v.state.get(p) != Some(&St::Dirty))
            .unwrap();
        let rest = offset + bytes.len() as u64 - first * PAGE;
        match g.request(k, c, f, 0, node, first * PAGE, rest, false) {
            Answer::Granted(_) => {}
            Answer::Refused(st) => return Err(st),
            Answer::Held => panic!("a call's request is never held"),
        }
    }
    panic!("a write that was granted never went in")
}

fn pass(g: &mut Grants, k: &mut Kernel, c: &mut Cache, f: &mut Fs<MemDevice>) -> Vec<Step> {
    g.begin_pass();
    let mut out = Vec::new();
    loop {
        match g.step(k, c, f, 0) {
            Step::Idle => break,
            s => out.push(s),
        }
    }
    out
}

fn open_file(c: &mut Cache, k: &mut Kernel, f: &mut Fs<MemDevice>, name: &str) -> NodeId {
    let id = file(f, name);
    c.open(k, id, 0).unwrap();
    id
}

#[test]
fn a_page_goes_dirty_only_with_a_grant_and_a_grant_is_a_run_at_least() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    assert!(!k.write(id, 0, b"x"), "no leave, no dirty page");
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 0, 1, false),
        Answer::Granted(64)
    );
    assert_eq!(
        k.log,
        vec![format!("grant {id} 0 64")],
        "a byte asks for a run's worth, one call"
    );
    assert!(k.write(id, 0, b"x"));
    assert_eq!(k.dirty_pages(id), vec![0]);
    // a write of 300 pages asks for what it wants, up to the most one request is granted
    let id2 = open_file(&mut c, &mut k, &mut f, "b");
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id2, 0, 300 * PAGE, false),
        Answer::Granted(256)
    );
    assert!(f.reserved() > 0, "blocks are promised");
}

#[test]
fn a_grant_is_written_back_in_one_transaction_with_the_kernels_size_and_time() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    k.clock = 777;
    let data = pattern(10 * PAGE as usize - 100, 5);
    app_write(&mut g, &mut k, &mut c, &mut f, id, 0, &data).unwrap();
    assert_eq!(
        c.figures(&mut k, id).unwrap().unwrap(),
        (data.len() as u64, 777),
        "the kernel's figures before any writeback"
    );
    assert_eq!(
        f.size(id).unwrap(),
        0,
        "the file system has not heard of it"
    );
    let steps = pass(&mut g, &mut k, &mut c, &mut f);
    assert_eq!(steps.len(), 1, "one grant, one step: {steps:?}");
    let Step::Done(n, back) = &steps[0] else {
        panic!("{steps:?}")
    };
    assert_eq!(
        (*n, back.transactions, back.cleaned, back.bytes),
        (id, 1, 10, data.len() as u64)
    );
    assert_eq!(
        all(&mut f, id),
        data,
        "the bytes, and not a byte of the last page's padding"
    );
    assert_eq!(f.size(id).unwrap(), data.len() as u64);
    assert_eq!(f.mtime(id).unwrap(), 777, "the time is the kernel's");
    assert_eq!(
        (f.reserved(), f.overruns()),
        (0, 0),
        "the promise is spent and what was left is back"
    );
    assert!(k.dirty_pages(id).is_empty() && !g.is_dirty(id));
    assert_eq!(g.dirty_pages(), 0);
}

#[test]
fn the_unspent_pages_of_a_grant_are_taken_back_before_its_writeback() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    app_write(&mut g, &mut k, &mut c, &mut f, id, 0, b"hello").unwrap();
    assert_eq!(k.granted(id), 63);
    pass(&mut g, &mut k, &mut c, &mut f);
    assert_eq!(
        k.granted(id),
        0,
        "revoked: no page can go dirty behind the promise's back"
    );
    assert!(!k.write(id, PAGE, b"x"));
}

#[test]
fn ten_thousand_dirty_pages_of_ten_files_are_written_in_at_most_a_run_a_transaction() {
    let mut f = fs(40_000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(1 << 30));
    let ids: Vec<NodeId> = (0..10)
        .map(|i| open_file(&mut c, &mut k, &mut f, &format!("f{i}")))
        .collect();
    let page = vec![0xABu8; PAGE as usize];
    for &id in &ids {
        for p in 0..1000u64 {
            app_write(&mut g, &mut k, &mut c, &mut f, id, p * PAGE, &page).unwrap();
        }
    }
    // (the writes meet the volume's room on the way, and the oldest records are written back to make it: the pages are written in runs all the same)
    let steps = pass(&mut g, &mut k, &mut c, &mut f);
    for s in &steps {
        let Step::Done(_, b) = s else { panic!("{s:?}") };
        assert!(b.cleaned <= 64, "a step writes at most a run: {b:?}");
    }
    let txns = g.stats().transactions;
    assert!(
        txns <= 10_000 / 64 + 10,
        "{txns} transactions for 10,000 pages"
    );
    assert!(txns >= 10_000 / 64, "{txns}: whole runs");
    for &id in &ids {
        assert_eq!(f.size(id).unwrap(), 1000 * PAGE);
        assert!(k.dirty_pages(id).is_empty());
    }
    assert_eq!((f.reserved(), f.overruns()), (0, 0));
}

#[test]
fn a_thousand_files_of_one_byte_are_all_granted_while_blocks_are_free_and_none_is_held_over() {
    // a pool that holds a thousand runs' promises (64 pages each) nowhere near: the spare grants of the files already written to come back first, and a promise shrinks to the pages spent
    let mut f = fs(6000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(1 << 30));
    let ids: Vec<NodeId> = (0..1000)
        .map(|i| open_file(&mut c, &mut k, &mut f, &format!("f{i}")))
        .collect();
    for (i, &id) in ids.iter().enumerate() {
        app_write(&mut g, &mut k, &mut c, &mut f, id, 0, &[1u8])
            .unwrap_or_else(|st| panic!("file {i} refused with {st}: blocks were free"));
    }
    assert!(
        g.stats().revoked_files > 0,
        "the spare grants were taken back to make room"
    );
    assert_eq!(g.held(), 0, "nothing is held with nothing in flight");
    pass(&mut g, &mut k, &mut c, &mut f);
    for &id in &ids {
        assert_eq!(all(&mut f, id), vec![1u8]);
    }
    assert_eq!((f.reserved(), f.overruns()), (0, 0));
}

#[test]
fn a_full_disk_refuses_the_grant_with_no_space_at_the_write_and_never_after_it() {
    let mut f = fs(1200);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(1 << 30));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let mut written = 0u64;
    let data = vec![9u8; PAGE as usize];
    loop {
        match app_write(&mut g, &mut k, &mut c, &mut f, id, written * PAGE, &data) {
            Ok(()) => written += 1,
            Err(st) => {
                assert_eq!(st, status::NO_SPACE, "the refusal is NO_SPACE");
                break;
            }
        }
        assert!(written < 5000, "the disk never filled");
    }
    assert!(written > 10, "{written} pages fit");
    assert_eq!(k.grant_failures.last().map(|x| x.3), Some(status::NO_SPACE));
    // everything that was accepted reaches the disk, with nothing refused after the fact
    let steps = pass(&mut g, &mut k, &mut c, &mut f);
    assert!(
        steps.iter().all(|s| matches!(s, Step::Done(..))),
        "{steps:?}"
    );
    assert_eq!(f.size(id).unwrap(), written * PAGE);
    assert_eq!(f.overruns(), 0);
}

#[test]
fn a_refused_writeback_puts_the_pages_back_dirty_keeps_the_promise_and_is_tried_again() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(1 << 30));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    app_write(
        &mut g,
        &mut k,
        &mut c,
        &mut f,
        id,
        0,
        &pattern(3 * PAGE as usize, 1),
    )
    .unwrap();
    let held = f.reserved();
    k.refuse_reads = true;
    let steps = pass(&mut g, &mut k, &mut c, &mut f);
    assert!(matches!(steps[..], [Step::Failed(..)]), "{steps:?}");
    assert_eq!(
        k.dirty_pages(id),
        vec![0, 1, 2],
        "dirty again, with nothing lost"
    );
    assert!(g.is_dirty(id), "the file stays on the list");
    assert_eq!(f.reserved(), held, "the promise is whole");
    assert_eq!(f.size(id).unwrap(), 0);
    assert!(
        g.flush_file(&mut k, &mut c, &mut f, id, 0).is_err(),
        "sync answers the error"
    );
    // the cause goes: the next pass writes it
    k.refuse_reads = false;
    let steps = pass(&mut g, &mut k, &mut c, &mut f);
    assert!(matches!(steps[..], [Step::Done(..)]), "{steps:?}");
    assert_eq!(all(&mut f, id), pattern(3 * PAGE as usize, 1));
    assert_eq!(f.reserved(), 0);
}

#[test]
fn a_write_the_file_system_refuses_leaves_the_pages_dirty_and_the_promise_whole() {
    let mut d = MemDevice::new(4000);
    mkfs(&mut d, [9; 16], "cache").unwrap();
    let mut f = Fs::open(
        mount(d).unwrap(),
        Limits {
            max_bytes: PAGE as usize,
            ..limits()
        },
    )
    .unwrap();
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(1 << 30));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    app_write(
        &mut g,
        &mut k,
        &mut c,
        &mut f,
        id,
        0,
        &pattern(3 * PAGE as usize, 1),
    )
    .unwrap();
    let held = f.reserved();
    let steps = pass(&mut g, &mut k, &mut c, &mut f);
    assert!(
        matches!(&steps[..], [Step::Failed(_, OpError::Fs(_))]),
        "{steps:?}"
    );
    assert_eq!(k.dirty_pages(id), vec![0, 1, 2]);
    assert_eq!(f.reserved(), held);
    assert_eq!(f.size(id).unwrap(), 0, "nothing changed in the file system");
    assert_eq!(k.fails, 1, "pager_writeback_fail");
}

#[test]
fn spare_grants_come_back_before_a_refusal_for_the_budget_or_for_space() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let ids: Vec<NodeId> = (0..3)
        .map(|i| open_file(&mut c, &mut k, &mut f, &format!("f{i}")))
        .collect();
    // two files take 128 pages of grant each hold nothing dirty: the limit (2 x 64)
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, ids[0], 0, PAGE, false),
        Answer::Granted(64)
    );
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, ids[1], 0, PAGE, false),
        Answer::Granted(64)
    );
    assert_eq!(g.dirty_pages(), 128);
    // the third finds the limit: the oldest spare is taken back, and the request is granted
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, ids[2], 0, PAGE, false),
        Answer::Granted(64)
    );
    assert!(k.revokes >= 1);
    assert_eq!(k.granted(ids[0]), 0, "the oldest file's spare went");
    assert!(g.dirty_pages() <= 128);
}

#[test]
fn over_the_limit_a_call_is_refused_at_once_with_budget_and_a_fault_is_held_not_refused() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let page = vec![1u8; PAGE as usize];
    // 128 pages dirty: the limit, with no spare grant left to take back
    for p in 0..128u64 {
        app_write(&mut g, &mut k, &mut c, &mut f, id, p * PAGE, &page).unwrap();
    }
    assert!(g.wants_writeback());
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 128 * PAGE, PAGE, false),
        Answer::Refused(status::BUDGET)
    );
    assert_eq!(
        k.grant_failures.last().map(|x| x.3),
        Some(status::BUDGET),
        "pager_fail_grant with the new status"
    );
    // a fault's request is held while a writeback is under way, and never refused
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 130 * PAGE, PAGE, true),
        Answer::Held
    );
    assert_eq!(g.held(), 1);
    assert_eq!(k.grant_failures.len(), 1, "a held fault is not failed");
    // a call for the page a fault waits on is granted its page even over the limit (the refusal would end the fault too)
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 130 * PAGE, PAGE, false),
        Answer::Granted(1)
    );
    // the writeback makes room: the held request is served at the end of the pass
    let steps = pass(&mut g, &mut k, &mut c, &mut f);
    assert!(
        steps.iter().all(|s| matches!(s, Step::Done(..))),
        "{steps:?}"
    );
    assert_eq!(g.held(), 0, "the fault was served when the pass ended");
}

#[test]
fn a_fault_is_granted_over_the_limit_when_no_writeback_is_there_to_wait_for() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let page = vec![1u8; PAGE as usize];
    for p in 0..128u64 {
        app_write(&mut g, &mut k, &mut c, &mut f, id, p * PAGE, &page).unwrap();
    }
    pass(&mut g, &mut k, &mut c, &mut f);
    // the pass is over and the files are clean: a fault is granted at once
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 200 * PAGE, PAGE, true),
        Answer::Granted(64)
    );
}

#[test]
fn clean_pages_a_writer_still_pays_for_are_dropped_at_once() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(1 << 30));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    app_write(
        &mut g,
        &mut k,
        &mut c,
        &mut f,
        id,
        0,
        &pattern(2 * PAGE as usize, 1),
    )
    .unwrap();
    k.unpaid = 2;
    pass(&mut g, &mut k, &mut c, &mut f);
    assert!(
        k.vmos[&id].data.is_empty(),
        "decommitted at once: the writer is credited"
    );
    assert!(k.decommits >= 1);
}

#[test]
fn a_cut_and_a_growth_are_the_files_and_the_vmos_together() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(1 << 30));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let data = pattern(3 * PAGE as usize, 2);
    app_write(&mut g, &mut k, &mut c, &mut f, id, 0, &data).unwrap();
    g.flush_file(&mut k, &mut c, &mut f, id, 0).unwrap();
    c.set_size(&mut k, &mut f, id, PAGE + 10).unwrap();
    assert_eq!(k.vmos[&id].content, PAGE + 10);
    assert_eq!(f.size(id).unwrap(), PAGE + 10);
    c.set_size(&mut k, &mut f, id, 3 * PAGE).unwrap();
    let want = {
        let mut v = data[..PAGE as usize + 10].to_vec();
        v.resize(3 * PAGE as usize, 0);
        v
    };
    assert_eq!(all(&mut f, id), want, "the file reads zeros past the cut");
    for p in 0..3 {
        let got = read_page(&mut c, &mut k, &mut f, id, p).unwrap();
        assert_eq!(got, expect(&want, p), "page {p} is what the file holds");
    }
}

#[test]
fn a_forgotten_file_gives_its_promises_back() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(1 << 30));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    app_write(&mut g, &mut k, &mut c, &mut f, id, 0, b"x").unwrap();
    assert!(f.reserved() > 0);
    g.forget(&mut f, id);
    assert_eq!((f.reserved(), g.dirty_pages(), g.dirty_files()), (0, 0, 0));
}

/// The livelock of the first boot of the budget test: a grant made at the budget started a pass at once, the pass took the grant back before the writer had stored a page, the
/// writer asked again, and so for ever (one hart: the server never gave the writer the turn it needed). A pass writes only a record that has a dirty page; a grant nothing has been
/// stored under is a spare, which the budget takes back only when it needs the room.
#[test]
fn a_pass_does_not_take_back_a_grant_nothing_was_stored_under() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    // the first call asks for 16 pages and is granted 64 (a record): the budget is reached by the grant alone
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 0, 16 * PAGE, false),
        Answer::Granted(64)
    );
    assert!(g.wants_writeback(), "the budget is reached");
    let revokes = k.revokes;
    g.begin_pass();
    assert!(
        matches!(g.step(&mut k, &mut c, &mut f, 0), Step::Idle),
        "nothing is dirty: the pass has nothing to write"
    );
    assert_eq!(
        k.revokes, revokes,
        "and the writer's grant is still its own"
    );
    // the writer stores one page: the next pass writes that record, and the rest of the grant is taken back with it
    assert!(k.write(id, 0, &[7u8; PAGE as usize]));
    g.begin_pass();
    assert!(matches!(g.step(&mut k, &mut c, &mut f, 0), Step::Done(..)));
    assert!(k.revokes > revokes, "the rest of the record was revoked");
}

/// A fault at the limit is held while a pass is under way and granted when the pass ends, even when every writeback of it failed: the writeback is what it waited for, and it was tried. It
/// is never refused.
#[test]
fn a_fault_at_the_limit_with_every_writeback_failing_is_granted_when_the_pass_ends() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let page = vec![1u8; PAGE as usize];
    for p in 0..128u64 {
        app_write(&mut g, &mut k, &mut c, &mut f, id, p * PAGE, &page).unwrap();
    }
    k.refuse_reads = true;
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 300 * PAGE, PAGE, true),
        Answer::Held
    );
    let steps = pass(&mut g, &mut k, &mut c, &mut f);
    assert!(
        steps.iter().all(|s| matches!(s, Step::Failed(..))),
        "{steps:?}"
    );
    assert_eq!(g.held(), 0, "the fault was served when the pass ended");
    assert!(k.grant_failures.is_empty(), "and nothing was failed");
    assert!(k.vmos[&id].granted.contains(&300), "its page is granted");
}

/// The second livelock of the first boots: a write of 200 pages (the kernel looks at the whole of a write before its first byte) was granted 128, asked for the rest at the limit, and the server took its
/// own first 128 grants back as spares to make room: the write asked for them again, for ever. The grants of the file a request is for are not taken back to make room for it: the rest is refused at
/// once, the write goes short with the part it holds the leave for, and the part is written.
#[test]
fn a_write_larger_than_the_limit_keeps_its_first_part_and_is_refused_the_rest() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 0, 200 * PAGE, false),
        Answer::Granted(128)
    );
    let revokes = k.revokes;
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 128 * PAGE, 72 * PAGE, false),
        Answer::Refused(status::BUDGET)
    );
    assert_eq!(k.revokes, revokes, "the first part is still granted");
    assert!((0..128u64).all(|p| k.vmos[&id].granted.contains(&p)));
    // the write goes short, stores the part, and a pass writes it; the rest is asked for again and granted
    for p in 0..128u64 {
        assert!(k.write(id, p * PAGE, &[9u8; PAGE as usize]));
    }
    pass(&mut g, &mut k, &mut c, &mut f);
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 128 * PAGE, 72 * PAGE, false),
        Answer::Granted(72)
    );
}

/// The suite's budget test on the host: 400 pages in calls of 200 on a volume of 1,536 blocks (6 MiB) with a budget of 64 pages, the kernel's way (a call looks at the whole of itself, asks for the
/// first page without leave to its end, and writes the part it holds leave for when the rest is refused: BUDGET, or NO_SPACE when only one promise fits), and the caller's (a `sync` when a call
/// moved nothing). A call that moves nothing after a `sync` is a failure: the volume has room.
#[test]
fn big_calls_go_through_on_a_small_volume_with_a_syncs_help() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let (mut off, mut shorts, mut stuck) = (0u64, 0u32, 0);
    while off < 400 {
        let end = (off + 200).min(400);
        loop {
            let first = (off..end).find(|p| {
                !k.vmos[&id].granted.contains(p) && k.vmos[&id].state.get(p) != Some(&St::Dirty)
            });
            let Some(first) = first else { break };
            match g.request(
                &mut k,
                &mut c,
                &mut f,
                0,
                id,
                first * PAGE,
                (end - first) * PAGE,
                false,
            ) {
                Answer::Granted(_) => {}
                Answer::Refused(st) => {
                    assert!(st == status::BUDGET || st == status::NO_SPACE, "{st}");
                    break;
                }
                Answer::Held => panic!("held"),
            }
        }
        // the part with leave is stored
        let mut n = 0;
        for p in off..end {
            if !k.write(id, p * PAGE, &[3u8; PAGE as usize]) {
                break;
            }
            n += 1;
        }
        if n == 0 {
            stuck += 1;
            assert!(
                stuck < 3,
                "a call that moves nothing after a sync: the volume has room"
            );
            g.flush_file(&mut k, &mut c, &mut f, id, 0).unwrap();
            f.commit().unwrap();
        } else {
            stuck = 0;
            shorts += u32::from(off + n < end);
        }
        off += n;
        // (a pass between calls, as the server's loop runs one)
        pass(&mut g, &mut k, &mut c, &mut f);
    }
    assert!(shorts >= 1, "a call was cut short by the limit");
    g.flush_file(&mut k, &mut c, &mut f, id, 0).unwrap();
    assert_eq!(f.size(id).unwrap(), 400 * PAGE);
}

/// A volume with no room for a promise of 64 pages still takes smaller grants: the writer is refused for space only when not even a page can be promised, so a volume is filled well past what
/// 64-page promises would allow (a promise of 64 pages costs several hundred blocks on a volume of 1,536).
#[test]
fn a_small_volume_is_filled_by_smaller_grants_before_it_is_refused() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let page = vec![5u8; PAGE as usize];
    let mut pages = 0u64;
    loop {
        match app_write(&mut g, &mut k, &mut c, &mut f, id, pages * PAGE, &page) {
            Ok(()) => pages += 1,
            Err(st) => {
                assert_eq!(st, status::NO_SPACE);
                break;
            }
        }
        if pages.is_multiple_of(16) {
            pass(&mut g, &mut k, &mut c, &mut f);
        }
        assert!(pages < 1536);
    }
    assert!(
        pages >= 850,
        "{pages} pages of 1,536 blocks before the refusal"
    );
    g.flush_file(&mut k, &mut c, &mut f, id, 0).unwrap();
    f.commit().unwrap();
    assert_eq!(
        f.size(id).unwrap(),
        pages * PAGE,
        "what was accepted is on the volume"
    );
}

/// The same with no pass of writeback between the calls (the server's commit interval is 2 s: a writer fills a small volume well inside it): the grants of the file's own written pages are written back to
/// free their promises when a promise does not fit, and the volume is not refused at a sixth of its blocks.
#[test]
fn a_small_volume_is_filled_by_one_writer_with_no_pass_between_its_calls() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let page = vec![5u8; PAGE as usize];
    let mut pages = 0u64;
    loop {
        match app_write(&mut g, &mut k, &mut c, &mut f, id, pages * PAGE, &page) {
            Ok(()) => pages += 1,
            Err(st) => {
                assert_eq!(st, status::NO_SPACE);
                break;
            }
        }
        assert!(pages < 1536);
    }
    assert!(
        pages >= 850,
        "{pages} pages of 1,536 blocks before the refusal"
    );
    g.flush_file(&mut k, &mut c, &mut f, id, 0).unwrap();
    assert_eq!(f.size(id).unwrap(), pages * PAGE);
}
