//! `fsd`'s page cache and its grants (T316, T317, STR10; `doofs::cache`, `doofs::grants`) against a fake of the kernel's pager and the real file system on a memory disk: a page supplied once per request
//! with the file's bytes, only the oldest clean pages dropped to stay within the cap, a page the kernel dropped asked for again, a dirty page never dropped; and the dirty pages of the streams and mappings of a
//! file VMO a pager made: a page goes dirty only with a grant (blocks promised for it), the grants are written back in one transaction each and in runs, the budget refuses a call and holds a fault, a
//! refused writeback leaves the pages dirty and the promise whole. The random run keeps the count, the promises and the list of files whole after every operation; mutation checks are in
//! `docs/reference/TEST-TOOLS.md`.

use doofs::cache::{
    Cache, Cleaned, DirtyList, OpError, PagerError, Pages, Served, Source, KEPT, OUT_OF_RANGE,
    PAGE, PENDING,
};
use doofs::grants::{status, Answer, Grants, RoomDone, RoomError, Step, Why};
use doofs::{Fs, NodeId, Reservation, ROOT};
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

/// What the kernel does with a pager's file VMO (STR3, STR4), by its rules: a page is there once supplied (a supply of a page already there is left as it is and counted), a touch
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
    /// Every `dirty` query fails (a kernel that cannot be asked).
    pub fail_dirty: bool,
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
    /// Files the pager was told of a dirty page of (the kernel's `told`: re-armed by a query that reaches the end of the file) and the notices owed (a store into a file not told).
    pub told: BTreeSet<NodeId>,
    pub notices: Vec<NodeId>,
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
        if self.told.insert(node) {
            self.notices.push(node);
        }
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
        if self.fail_dirty {
            return Err(PagerError(-4));
        }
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
        // (a look that reaches the end of the file re-arms the notice of the next store, as the kernel's `dirty_query` does)
        if count > 0 && (page + count) * PAGE >= v.content {
            self.told.remove(&node);
        }
        let v = &self.vmos[&node];
        Ok(DirtyList {
            // (as `fsd`'s: a query of no page reads nothing, the header with it)
            content_size: if count == 0 { 0 } else { v.content },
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
    let mut f = fs(90_000);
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
    // (the volume is large enough for every record's promise: a 64-page promise costs 350 to 700 blocks, 156 records are outstanding at once. On a tight volume (40,000 blocks: 290 transactions, 60,000: 248)
    // the grants that no plain promise fits are smaller records, and the transactions smaller with them; the step still writes at most a run)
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
        g.flush_file(&mut k, &mut c, &mut f, id, 0, true).is_err(),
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
        g.request(&mut k, &mut c, &mut f, 0, ids[0], 0, 64 * PAGE, false),
        Answer::Granted(64)
    );
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, ids[1], 0, 64 * PAGE, false),
        Answer::Granted(64)
    );
    assert_eq!(g.dirty_pages(), 128);
    // (T394: both grants are fresh, made for the pages asked and nothing stored under them: no request takes them back)
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, ids[2], 0, PAGE, false),
        Answer::Refused(status::BUDGET)
    );
    assert_eq!(k.revokes, 0, "a fresh grant is never taken back");
    // the kernel says the first file's grant went unused: it is an ordinary spare, and the third finds the limit: the oldest spare is taken back, and the request is granted
    g.unused(ids[0], 0, 64 * PAGE);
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
    g.flush_file(&mut k, &mut c, &mut f, id, 0, true).unwrap();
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
            g.flush_file(&mut k, &mut c, &mut f, id, 0, true).unwrap();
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
    g.flush_file(&mut k, &mut c, &mut f, id, 0, true).unwrap();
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
    g.flush_file(&mut k, &mut c, &mut f, id, 0, true).unwrap();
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
    g.flush_file(&mut k, &mut c, &mut f, id, 0, true).unwrap();
    assert_eq!(f.size(id).unwrap(), pages * PAGE);
}

// ------------------------------------------------------------------------------------------------ the review of #1413

/// B1: a record shrunk by taking its spare pages back (a promise for the pages spent only) is not written once a newer grant of the same file lands in its old window, since a record's writeback writes the
/// whole of its window and the dirty pages of the newer grant would exceed its promise: the record is written back before a grant that meets its window is made.
#[test]
fn a_record_shrunk_by_a_revoke_is_written_before_a_newer_grant_meets_its_window() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let b = open_file(&mut c, &mut k, &mut f, "b");
    let page = vec![1u8; PAGE as usize];
    // B: three pages dirty in a record of 64
    app_write(&mut g, &mut k, &mut c, &mut f, b, 0, &page.repeat(3)).unwrap();
    // A: takes the budget to the limit, and its next request takes B's spare back (B's record is shrunk to the three pages)
    app_write(&mut g, &mut k, &mut c, &mut f, a, 0, &page).unwrap();
    app_write(&mut g, &mut k, &mut c, &mut f, a, 64 * PAGE, &page).unwrap();
    assert!(k.revokes > 0, "B's spare grant was taken back");
    // B writes on, from page 3: a new grant in the old window of the shrunk record
    app_write(
        &mut g,
        &mut k,
        &mut c,
        &mut f,
        b,
        3 * PAGE,
        &page.repeat(36),
    )
    .unwrap();
    for n in 0..3 {
        let steps = pass(&mut g, &mut k, &mut c, &mut f);
        assert!(
            steps.iter().all(|s| matches!(s, Step::Done(..))),
            "pass {n}: {steps:?}"
        );
    }
    assert!(
        k.dirty_pages(b).is_empty(),
        "B is written: {:?}",
        k.dirty_pages(b)
    );
    assert_eq!(g.dirty_pages(), 0);
}

/// B2: a call whose range holds the page a fault waits on is refused for the budget only for the pages no fault waits on: the refusal of the whole range would end the fault, which is never refused.
#[test]
fn a_calls_refusal_for_the_budget_spares_the_pages_a_held_fault_waits_on() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let page = vec![1u8; PAGE as usize];
    for p in 0..128u64 {
        app_write(&mut g, &mut k, &mut c, &mut f, id, p * PAGE, &page).unwrap();
    }
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 130 * PAGE, PAGE, true),
        Answer::Held
    );
    // a call for pages 128..133, the fault's page among them
    let r = g.request(&mut k, &mut c, &mut f, 0, id, 128 * PAGE, 5 * PAGE, false);
    assert_eq!(r, Answer::Refused(status::BUDGET));
    for &(n, at, count, _) in &k.grant_failures {
        assert!(
            n != id || at + count <= 130 || at > 130,
            "a refusal of pages {at}..{} covers the page a fault waits on",
            at + count
        );
    }
    assert!(
        k.grant_failures
            .iter()
            .any(|x| x.1 == 128 && x.3 == status::BUDGET),
        "the pages before it are refused: {:?}",
        k.grant_failures
    );
    assert!(
        k.vmos[&id].granted.contains(&130),
        "the fault's page is granted"
    );
    assert_eq!(
        g.held(),
        0,
        "and the fault's request is satisfied, no longer held"
    );
}

/// S1: a record taken back whose pages are all clean (or were never dirty) is dropped with its promise, whatever the way it came to be clean.
#[test]
fn a_taken_back_record_with_no_dirty_page_is_dropped_with_its_promise() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let b = open_file(&mut c, &mut k, &mut f, "b");
    let page = vec![1u8; PAGE as usize];
    app_write(&mut g, &mut k, &mut c, &mut f, b, 0, &page.repeat(2)).unwrap();
    app_write(&mut g, &mut k, &mut c, &mut f, a, 0, &page).unwrap();
    app_write(&mut g, &mut k, &mut c, &mut f, a, 64 * PAGE, &page).unwrap();
    assert!(k.revokes > 0, "B's record was taken back (two pages spent)");
    // the two pages are written (by the kernel's own cleaning, not by a pass: a `done` the server did not ask for)
    for p in 0..2 {
        k.vmos.get_mut(&b).unwrap().state.insert(p, St::Clean);
    }
    for _ in 0..2 {
        pass(&mut g, &mut k, &mut c, &mut f);
    }
    assert_eq!(g.dirty_pages(), 0, "nothing may be dirty");
    assert_eq!(f.reserved(), 0, "no promise is left held: {}", f.reserved());
    assert!(!g.is_dirty(a) && !g.is_dirty(b));
}

/// S5: a random run of writes, faults, passes (whole and part), single-file writebacks and cuts over three files and a small budget (so that the spare grants are taken back, records shrink and new grants land in
/// the windows of shrunk ones), checking after every operation that the count of pages that may be dirty covers every page the kernel holds granted or dirty, that no record was ever written beyond its promise
/// (no step fails: there is room on the volume), that no failed grant covers the page a fault is held for, and, when everything is written, that the count, the promises, the list of files and the held faults are
/// all empty. It finds the records that were never written (B1: it fails without `settle`); the records never dropped (S1) have a test of their own, which this one does not replace.
#[test]
fn a_random_run_keeps_the_count_the_promises_and_the_writeback_whole() {
    for seed in 1..=200u64 {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % n
        };
        let mut f = fs(6000);
        let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
        let ids: Vec<NodeId> = (0..3)
            .map(|i| open_file(&mut c, &mut k, &mut f, &format!("f{i}")))
            .collect();
        let seen = std::cell::RefCell::new((0usize, Vec::<(NodeId, u64)>::new()));
        let check = |g: &Grants, k: &Kernel, what: &str| {
            let covered: u64 = ids
                .iter()
                .map(|id| {
                    let v = &k.vmos[id];
                    let mut s: BTreeSet<u64> = v.granted.clone();
                    s.extend(
                        v.state
                            .iter()
                            .filter(|(_, &st)| st != St::Clean)
                            .map(|(&p, _)| p),
                    );
                    s.len() as u64
                })
                .sum();
            assert!(
                g.dirty_pages() >= covered,
                "seed {seed}, {what}: the count {} does not cover {covered} granted or dirty pages",
                g.dirty_pages()
            );
            // no refusal of the kernel covers a page a fault was held for before the operation
            let mut seen = seen.borrow_mut();
            for &(node, page) in &seen.1 {
                assert!(
                    k.grant_failures[seen.0..]
                        .iter()
                        .all(|&(n, at, count, _)| n != node || page < at || page >= at + count),
                    "seed {seed}, {what}: a failed grant covers the page {page} a fault is held for"
                );
            }
            *seen = (k.grant_failures.len(), g.held_pages());
        };
        for step in 0..300 {
            let id = ids[next(3) as usize];
            let what = match next(10) {
                0..=4 => {
                    let (at, len) = (next(300), 1 + next(70));
                    let bytes = vec![step as u8; (len * PAGE) as usize];
                    let r = app_write(&mut g, &mut k, &mut c, &mut f, id, at * PAGE, &bytes);
                    assert!(
                        r.is_ok() || r == Err(status::BUDGET),
                        "seed {seed}: a write: {r:?}"
                    );
                    "write"
                }
                5 => {
                    // a fault: granted at once, or held while a writeback is under way
                    let at = next(300);
                    g.request(&mut k, &mut c, &mut f, 0, id, at * PAGE, PAGE, true);
                    "fault"
                }
                6 | 7 => {
                    g.begin_pass();
                    for _ in 0..1 + next(4) {
                        match g.step(&mut k, &mut c, &mut f, 0) {
                            Step::Failed(n, e) => panic!("seed {seed}: step failed on {n}: {e:?}"),
                            Step::Idle => break,
                            Step::Done(..) => {}
                        }
                    }
                    "part of a pass"
                }
                8 => {
                    g.flush_file(&mut k, &mut c, &mut f, id, 0, true)
                        .unwrap_or_else(|e| panic!("seed {seed}: flush_file {e:?}"));
                    "flush_file"
                }
                _ => {
                    g.flush_file(&mut k, &mut c, &mut f, id, 0, false).unwrap();
                    let to = next(200) * PAGE + next(PAGE);
                    c.set_size(&mut k, &mut f, id, to).unwrap();
                    "cut"
                }
            };
            check(&g, &k, what);
        }
        // everything written: nothing is counted, promised, listed or held
        for _ in 0..3 {
            let steps = pass(&mut g, &mut k, &mut c, &mut f);
            assert!(
                steps.iter().all(|s| matches!(s, Step::Done(..))),
                "seed {seed}: {steps:?}"
            );
        }
        for &id in &ids {
            g.flush_file(&mut k, &mut c, &mut f, id, 0, true).unwrap();
        }
        assert_eq!(g.held(), 0, "seed {seed}");
        for _ in 0..2 {
            pass(&mut g, &mut k, &mut c, &mut f);
            for &id in &ids {
                g.flush_file(&mut k, &mut c, &mut f, id, 0, true).unwrap();
            }
        }
        assert_eq!(
            (g.dirty_pages(), g.dirty_files(), f.reserved(), f.overruns()),
            (0, 0, 0, 0),
            "seed {seed}: count, files, promised blocks, overruns"
        );
        for &id in &ids {
            assert!(k.dirty_pages(id).is_empty(), "seed {seed}");
            assert!(k.vmos[&id].granted.is_empty(), "seed {seed}: grants left");
        }
    }
}

// ------------------------------------------------------------------------------------------------ the tests of the old shape that still hold

#[test]
fn a_trim_to_a_target_drops_the_oldest_clean_pages_and_keeps_the_dirty_ones() {
    // T322: `memd` asks a pager to trim; the pager drops down to a target, never below what the kernel keeps
    let (mut f, id, data) = setup(20 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 20 * 4096).unwrap();
    for page in 0..20 {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page))
        );
    }
    assert_eq!(c.resident(), 20);
    c.trim_to(&mut k, 10);
    assert_eq!(c.resident(), 10);
    assert_eq!(c.held(id), (10..20).collect::<Vec<_>>(), "the oldest went");
    assert_eq!(k.vmos[&id].data.len(), 10, "and the kernel's count agrees");
    // a target above what is held changes nothing
    c.trim_to(&mut k, 50);
    assert_eq!(c.resident(), 10);
    // a dirty page stays whatever the target: the rest go
    let mut g = Grants::new(1 << 30);
    app_write(&mut g, &mut k, &mut c, &mut f, id, 15 * PAGE, &[0xee; 4096]).unwrap();
    assert_eq!(k.state(id, 15), Some(St::Dirty));
    c.trim_to(&mut k, 0);
    assert_eq!(c.held(id), vec![15], "only the dirty page is left");
    assert_eq!(c.resident(), 1);
    assert_eq!(k.state(id, 15), Some(St::Dirty));
    // the cap itself is untouched, and what was dropped is asked for again
    assert_eq!(c.cap(), Some(100));
    assert_eq!(
        read_page(&mut c, &mut k, &mut f, id, 3),
        Some(expect(&data, 3))
    );
}

#[test]
fn a_page_the_kernel_dropped_is_asked_for_again_and_supplied_again() {
    let (mut f, id, data) = setup(8192);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(10));
    c.open(&mut k, id, 8192).unwrap();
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
}

/// A dirty page is never dropped by the cache's cap, and once a writeback has made it clean it is the oldest clean page and goes.
#[test]
fn a_dirty_page_is_never_evicted_and_a_writeback_makes_it_evictable() {
    let (mut f, id, _) = setup(10 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(3));
    let mut g = Grants::new(1 << 30);
    c.open(&mut k, id, 10 * 4096).unwrap();
    read_page(&mut c, &mut k, &mut f, id, 0).unwrap();
    app_write(&mut g, &mut k, &mut c, &mut f, id, 1, &[0x99]).unwrap();
    for page in 1..10 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
        assert!(
            k.vmos[&id].data.contains_key(&0),
            "page 0 is the oldest and dirty: still there after page {page}"
        );
    }
    assert!(c.held(id).contains(&0));
    g.flush_file(&mut k, &mut c, &mut f, id, 0, true).unwrap();
    assert_eq!(f.read(id, 1, 1).unwrap(), vec![0x99]);
    // read on: now it is the oldest clean page and goes
    for page in 1..10 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    assert!(!c.held(id).contains(&0), "page 0 was evicted once clean");
    assert!(c.resident() <= 3);
}

/// A store to a page while its writeback is under way (the kernel puts the page in transit and a store takes it back to dirty, with a grant of its own) is written by a later writeback: the first one
/// cleans what is still in transit and nothing else.
#[test]
fn a_page_stored_to_again_during_its_writeback_is_dirty_still_and_is_written_again() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(1 << 30));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    app_write(&mut g, &mut k, &mut c, &mut f, id, 0, &[1u8; 4096]).unwrap();
    // (the kernel's transit: the writeback began, the page is read, and the mapper stores before the done)
    assert_eq!(k.writeback_begin(id, 0, 1), Ok(1));
    k.vmos.get_mut(&id).unwrap().state.insert(0, St::Dirty);
    k.vmos.get_mut(&id).unwrap().data.get_mut(&0).unwrap()[5] = 0x22;
    assert_eq!(
        k.writeback_done(id, 0, 1).unwrap().clean,
        0,
        "done cleans nothing: the page was stored to"
    );
    assert_eq!(k.state(id, 0), Some(St::Dirty));
    // the grant of the store: a fault's request, granted, and the page is dirty under a record of its own
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 0, PAGE, true),
        Answer::Granted(64)
    );
    let steps = pass(&mut g, &mut k, &mut c, &mut f);
    assert!(
        steps.iter().all(|s| matches!(s, Step::Done(..))),
        "{steps:?}"
    );
    assert_eq!(k.state(id, 0), Some(St::Clean));
    assert_eq!(
        f.read(id, 5, 1).unwrap(),
        vec![0x22],
        "the second store is on the disk"
    );
}

/// S6: the spare grants come back for room on the volume as well as for the budget: a file that holds the promises of nearly every free block, unspent, gives them back when another's request finds none.
#[test]
fn spare_grants_come_back_before_a_refusal_for_space() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let b = open_file(&mut c, &mut k, &mut f, "b");
    // a's one request for 256 pages is granted what the volume's blocks promise, none of it spent
    let Answer::Granted(n) = g.request(&mut k, &mut c, &mut f, 0, a, 0, 256 * PAGE, false) else {
        panic!("a is granted what fits")
    };
    assert!(n >= 64, "{n} pages");
    let revokes = k.revokes;
    // b finds no block to promise: a's grant is fresh (T394), so nothing comes back and b is refused for the budget, not for space
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, b, 0, 64 * PAGE, false),
        Answer::Refused(status::BUDGET)
    );
    assert_eq!(k.revokes, revokes);
    // the kernel says it went unused: a's spare comes back, and b is granted
    g.unused(a, 0, 256 * PAGE);
    let r = g.request(&mut k, &mut c, &mut f, 0, b, 0, 64 * PAGE, false);
    assert!(matches!(r, Answer::Granted(m) if m >= 64), "{r:?}");
    assert!(k.revokes > revokes, "a's grants were taken back");
    assert!(
        k.granted(a) < n as usize,
        "{} of a's {n} are left",
        k.granted(a)
    );
}

/// S6: a call is refused for the budget while a fault is held for another key (the fault's request waits for the writeback, the call is not made to wait with it).
#[test]
fn a_call_is_refused_at_once_while_a_fault_is_held_for_another_key() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let page = vec![1u8; PAGE as usize];
    for p in 0..128u64 {
        app_write(&mut g, &mut k, &mut c, &mut f, id, p * PAGE, &page).unwrap();
    }
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 130 * PAGE, PAGE, true),
        Answer::Held
    );
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 200 * PAGE, PAGE, false),
        Answer::Refused(status::BUDGET)
    );
    assert_eq!(g.held(), 1, "the fault is still held");
    assert!(
        k.grant_failures
            .iter()
            .all(|x| x.1 + x.2 <= 130 || x.1 > 130),
        "and nothing was failed on its page"
    );
}

// ------------------------------------------------------------------------------------------------ the re-review of the fix

/// S-a: two held faults on neighbouring pages are one range for a call that meets them; on a nearly full volume the grant of the range may be a part of it, and the fault the part does not cover stays
/// held (it is neither dropped from the queue nor failed): it is granted when the writeback ends.
#[test]
fn a_partial_grant_for_two_merged_held_faults_leaves_the_second_held() {
    let mut f = fs(2000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let page = vec![1u8; PAGE as usize];
    for p in 0..128u64 {
        app_write(&mut g, &mut k, &mut c, &mut f, id, p * PAGE, &page).unwrap();
    }
    // no writeback can make room (every one fails), and the blocks are drawn until a promise of two pages fails and one of a page fits (a promise of a page is 53 blocks here, of two 61)
    k.refuse_reads = true;
    let mut drawn: Vec<Reservation> = Vec::new();
    while let Ok(r) = f.reserve_pages(2) {
        drawn.push(r);
    }
    // (what is left is under 61: each exchange of a promise of two pages for one of a page leaves 8 more, until one page fits and two do not)
    for _ in 0..100 {
        if let Ok(one) = f.reserve_pages(1) {
            f.release_promise(one).unwrap();
            break;
        }
        f.release_promise(drawn.remove(0)).unwrap();
        drawn.push(f.reserve_pages(1).unwrap());
    }
    assert!(f.reserve_pages(2).is_err());
    let probe = f
        .reserve_pages(1)
        .expect("one page still fits when two do not");
    f.release_promise(probe).unwrap();
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 130 * PAGE, PAGE, true),
        Answer::Held
    );
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 131 * PAGE, PAGE, true),
        Answer::Held
    );
    assert_eq!(g.held(), 2);
    let r = g.request(&mut k, &mut c, &mut f, 0, id, 128 * PAGE, 5 * PAGE, false);
    assert_eq!(
        r,
        Answer::Refused(status::BUDGET),
        "the pages no fault waits on are refused"
    );
    let granted = &k.vmos[&id].granted;
    assert!(
        granted.contains(&130) && !granted.contains(&131),
        "{granted:?}"
    );
    assert_eq!(g.held(), 1, "the fault of page 131 is still held");
    for &(n, at, count, _) in &k.grant_failures {
        assert!(
            n != id || at + count <= 131 || at > 131,
            "a failure of {at}..{} covers the held fault",
            at + count
        );
    }
    for d in drawn {
        f.release_promise(d).unwrap();
    }
}

// ---- MakeRoom (STR10, OD451): the writer that was refused asks the server to write back, and the server answers when room is made ----

/// A file filled to the limit of a server of budget 64 (128 pages dirty, every record written by its transaction one at a time).
fn at_the_limit(f: &mut Fs<MemDevice>, k: &mut Kernel, c: &mut Cache, g: &mut Grants) -> NodeId {
    let id = open_file(c, k, f, "a");
    let page = vec![1u8; PAGE as usize];
    for p in 0..128u64 {
        app_write(g, k, c, f, id, p * PAGE, &page).unwrap();
    }
    id
}

/// Steps of the pass, one at a time, until `done` says so or the pass is over; what `MakeRoom` finished, with the kernel as it was when each was finished.
fn steps_until_done(
    g: &mut Grants,
    k: &mut Kernel,
    c: &mut Cache,
    f: &mut Fs<MemDevice>,
) -> (Vec<RoomDone>, usize) {
    g.begin_pass();
    let mut steps = 0;
    loop {
        let r = g.step(k, c, f, 0);
        if r != Step::Idle {
            steps += 1;
        }
        let done = g.take_done();
        if !done.is_empty() || r == Step::Idle {
            return (done, steps);
        }
    }
}

#[test]
fn make_room_for_the_budget_writes_back_one_run_and_grants_before_it_answers() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = at_the_limit(&mut f, &mut k, &mut c, &mut g);
    // the write of 5 pages was refused for the budget
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 128 * PAGE, 5 * PAGE, false),
        Answer::Refused(status::BUDGET)
    );
    let dirty_before = k.dirty_pages(id).len();
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        7,
        id,
        (Some(128 * PAGE), 5 * PAGE),
        Why::Budget,
    );
    assert_eq!(g.rooms(), 1);
    assert!(g.take_done().is_empty(), "it waits for the pass");
    assert!(g.wants_writeback(), "and asks for one");
    let (done, steps) = steps_until_done(&mut g, &mut k, &mut c, &mut f);
    assert_eq!(steps, 1, "one record was enough");
    assert_eq!(done.len(), 1);
    let (allowed, written) = done[0].result.unwrap();
    assert_eq!(done[0].tag, 7);
    assert_eq!(allowed, 5 * PAGE, "all of the range fits now");
    assert!(
        written >= 64 * PAGE,
        "a record of the pages was written back: {written}"
    );
    // (granted before the answer: the pages are in the kernel's grants as the answer is taken)
    assert!((128..133).all(|p| k.vmos[&id].granted.contains(&p)));
    assert_eq!(
        k.dirty_pages(id).len() as u64,
        dirty_before as u64 - written / PAGE,
        "only what it wrote went"
    );
    assert!(
        !k.dirty_pages(id).is_empty(),
        "the rest of the dirty pages was left alone"
    );
    assert_eq!(g.rooms(), 0);
}

#[test]
fn an_append_asks_the_end_of_a_file_that_has_grown() {
    // (the end is the content size, which the kernel reports with any query of at least a page: a request for room at the end of a file of 64 pages is granted from page 64, not from 0)
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    let page = vec![1u8; PAGE as usize];
    for p in 0..64u64 {
        app_write(&mut g, &mut k, &mut c, &mut f, id, p * PAGE, &page).unwrap();
    }
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        1,
        id,
        (None, 4 * PAGE),
        Why::Budget,
    );
    assert_eq!(g.take_done().len(), 1);
    assert!(
        k.vmos[&id].granted.contains(&64),
        "granted at the end of the file"
    );
}

#[test]
fn make_room_with_nothing_dirty_is_answered_at_once() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = open_file(&mut c, &mut k, &mut f, "a");
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        1,
        id,
        (Some(0), 3 * PAGE),
        Why::Quota,
    );
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        2,
        id,
        (Some(0), 3 * PAGE),
        Why::Budget,
    );
    let done = g.take_done();
    assert_eq!(done.len(), 2);
    assert_eq!(done[0].result, Ok((3 * PAGE, 0)));
    assert_eq!(done[1].result, Ok((3 * PAGE, 0)), "granted: there is room");
    assert!(k.vmos[&id].granted.contains(&0));
    assert_eq!(g.rooms(), 0);
}

#[test]
fn make_room_for_the_quota_writes_back_all_that_was_dirty_when_it_came_and_no_more() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(256));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let b = open_file(&mut c, &mut k, &mut f, "b");
    let page = vec![1u8; PAGE as usize];
    for p in 0..100u64 {
        app_write(&mut g, &mut k, &mut c, &mut f, a, p * PAGE, &page).unwrap();
    }
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        9,
        a,
        (Some(100 * PAGE), PAGE),
        Why::Quota,
    );
    // a steady writer dirties more after the request came
    for p in 0..70u64 {
        app_write(&mut g, &mut k, &mut c, &mut f, b, p * PAGE, &page).unwrap();
    }
    let (done, _) = steps_until_done(&mut g, &mut k, &mut c, &mut f);
    assert_eq!(done.len(), 1);
    let (allowed, written) = done[0].result.unwrap();
    assert_eq!(allowed, PAGE);
    assert_eq!(written, 100 * PAGE, "all of a's, nothing of b's");
    assert!(k.dirty_pages(a).is_empty());
    assert_eq!(
        k.dirty_pages(b).len(),
        70,
        "what came after is not waited for"
    );
}

#[test]
fn a_room_waits_behind_the_fault_that_came_before_it_and_both_are_served_at_the_end() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = at_the_limit(&mut f, &mut k, &mut c, &mut g);
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, id, 300 * PAGE, PAGE, true),
        Answer::Held
    );
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        3,
        id,
        (Some(400 * PAGE), PAGE),
        Why::Budget,
    );
    assert_eq!(
        (g.held(), g.rooms()),
        (1, 1),
        "one queue: the fault, then the room"
    );
    assert!(g.take_done().is_empty());
    let (done, _) = steps_until_done(&mut g, &mut k, &mut c, &mut f);
    assert_eq!(done.len(), 1);
    assert_eq!(g.held(), 0, "the fault was served first");
    assert!(k.vmos[&id].granted.contains(&300) && k.vmos[&id].granted.contains(&400));
}

#[test]
fn a_dead_disk_ends_make_room_with_its_error() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = at_the_limit(&mut f, &mut k, &mut c, &mut g);
    k.refuse_reads = true;
    for (tag, why) in [(1u64, Why::Budget), (2, Why::Quota)] {
        g.make_room(
            &mut k,
            &mut c,
            &mut f,
            0,
            tag,
            id,
            (Some(500 * PAGE), PAGE),
            why,
        );
    }
    let mut done = Vec::new();
    g.begin_pass();
    while g.step(&mut k, &mut c, &mut f, 0) != Step::Idle {
        done.extend(g.take_done());
    }
    done.extend(g.take_done());
    assert_eq!(done.len(), 2, "neither is left waiting: {done:?}");
    for d in &done {
        assert!(
            matches!(d.result, Err(RoomError::Op(_))),
            "the error of the writeback: {d:?}"
        );
    }
    assert_eq!(g.rooms(), 0);
}

#[test]
fn an_append_asks_for_the_end_as_it_is_when_the_request_is_looked_at() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = at_the_limit(&mut f, &mut k, &mut c, &mut g);
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        4,
        id,
        (None, 2 * PAGE),
        Why::Budget,
    );
    assert_eq!(g.rooms(), 1, "the request waits for the writeback");
    // (the file grows between the request's arrival and its service: the end is the one when it is looked at)
    k.vmos.get_mut(&id).unwrap().content += 10 * PAGE;
    let (done, _) = steps_until_done(&mut g, &mut k, &mut c, &mut f);
    assert_eq!(done[0].result.unwrap().0, 2 * PAGE);
    // the file was 128 pages long at arrival and 138 when the request was served: its end is page 138
    assert!(k.vmos[&id].granted.contains(&138) && k.vmos[&id].granted.contains(&139));
    assert!(!k.vmos[&id].granted.contains(&128));
}

#[test]
fn an_append_whose_end_cannot_be_read_is_refused_and_not_granted_at_page_0() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = at_the_limit(&mut f, &mut k, &mut c, &mut g);
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        4,
        id,
        (None, 2 * PAGE),
        Why::Budget,
    );
    assert_eq!(g.rooms(), 1);
    k.fail_dirty = true;
    g.begin_pass();
    let _ = g.step(&mut k, &mut c, &mut f, 0);
    let done = g.take_done();
    assert_eq!(done.len(), 1);
    assert!(
        matches!(done[0].result, Err(RoomError::Query)),
        "{:?}",
        done[0].result
    );
    assert!(!k.vmos[&id].granted.contains(&0) || k.vmos[&id].granted.len() == 128);
}

#[test]
fn a_room_that_waits_is_finished_when_its_file_goes() {
    // (S-2: the server's record of the request and the client's call would wait for ever)
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = at_the_limit(&mut f, &mut k, &mut c, &mut g);
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        9,
        id,
        (Some(128 * PAGE), PAGE),
        Why::Budget,
    );
    assert_eq!(g.rooms(), 1);
    g.forget(&mut f, id);
    assert_eq!(g.rooms(), 0);
    let done = g.take_done();
    assert_eq!(done.len(), 1, "the request is answered");
    assert_eq!((done[0].tag, done[0].result), (9, Err(RoomError::Gone)));
}

#[test]
fn a_failed_pass_does_not_leave_its_error_for_the_next_one() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let id = at_the_limit(&mut f, &mut k, &mut c, &mut g);
    k.refuse_reads = true;
    g.begin_pass();
    while g.step(&mut k, &mut c, &mut f, 0) != Step::Idle {}
    assert!(g.last_failure().is_some());
    g.begin_pass();
    assert!(g.last_failure().is_none(), "a new pass starts clean");
    let _ = id;
}

#[test]
fn a_room_is_refused_for_space_only_when_what_it_named_is_all_written() {
    // (S-4: on a volume of any size, `MakeRoom` that ends with NO_SPACE ends it with nothing dirty left of the records it named: the writeback that would free blocks was waited for)
    let mut tried = 0;
    for size in (200..1400).step_by(7) {
        let mut f = fs(size);
        let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
        let id = open_file(&mut c, &mut k, &mut f, "a");
        let page = vec![1u8; PAGE as usize];
        let mut wrote = 0;
        for p in 0..128u64 {
            if app_write(&mut g, &mut k, &mut c, &mut f, id, p * PAGE, &page).is_err() {
                break;
            }
            wrote += 1;
        }
        if wrote == 0 {
            continue;
        }
        tried += 1;
        g.make_room(
            &mut k,
            &mut c,
            &mut f,
            0,
            1,
            id,
            (None, 8 * PAGE),
            Why::Budget,
        );
        let (done, _) = steps_until_done(&mut g, &mut k, &mut c, &mut f);
        let done = if done.is_empty() { g.take_done() } else { done };
        for d in done {
            if let Err(RoomError::Status(st)) = d.result {
                assert_eq!(st, -19);
                assert!(
                    k.dirty_pages(id).is_empty(),
                    "size {size}: refused for space with {} pages still dirty",
                    k.dirty_pages(id).len()
                );
            }
        }
    }
    assert!(tried > 20);
}

#[test]
fn a_room_grant_is_an_ordinary_spare_that_pins_nothing_though_no_notice_follows_it() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let a = at_the_limit(&mut f, &mut k, &mut c, &mut g);
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        1,
        a,
        (Some(128 * PAGE), 64 * PAGE),
        Why::Budget,
    );
    let (done, _) = steps_until_done(&mut g, &mut k, &mut c, &mut f);
    assert!(done[0].result.unwrap().0 > 0);
    // (T394, B1: it was granted and wrote nothing, and no notice will follow a room grant: it is an ordinary spare, so another file's writer at the limit gets room by taking it back, with nothing said)
    let b = open_file(&mut c, &mut k, &mut f, "b");
    let page = vec![2u8; PAGE as usize];
    let granted_a = k.granted(a);
    assert!(granted_a > 0);
    for p in 0..32u64 {
        app_write(&mut g, &mut k, &mut c, &mut f, b, p * PAGE, &page).unwrap();
    }
    assert!(k.granted(a) < granted_a, "a's spare grants were taken back");
}

/// T394: a grant made for the pages a write asked for is **fresh**: whatever other writers ask, nothing takes it back, and nothing writes it, until a page is seen dirty in it, the kernel says it went unused, or the file closes.
#[test]
fn a_fresh_grant_is_never_taken_back_whatever_others_ask() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let b = open_file(&mut c, &mut k, &mut f, "b");
    let others: Vec<NodeId> = (0..4)
        .map(|i| open_file(&mut c, &mut k, &mut f, &format!("o{i}")))
        .collect();
    // two writers are granted the limit between them and have not stored a byte (a waiter that never runs)
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, a, 0, 64 * PAGE, false),
        Answer::Granted(64)
    );
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, b, 0, 64 * PAGE, false),
        Answer::Granted(64)
    );
    let granted = (k.granted(a), k.granted(b));
    for i in 0..10_000u64 {
        let o = others[(i % 4) as usize];
        let r = g.request(&mut k, &mut c, &mut f, 0, o, (i % 7) * PAGE, PAGE, false);
        assert_eq!(r, Answer::Refused(status::BUDGET), "request {i}");
        g.begin_pass();
        assert!(
            g.step(&mut k, &mut c, &mut f, 0) == Step::Idle,
            "a pass writes no fresh record"
        );
    }
    assert_eq!(k.revokes, 0, "nothing was taken back");
    assert_eq!(k.begins, 0, "nothing was written");
    assert_eq!((k.granted(a), k.granted(b)), granted);
    // the kernel says a's grant went unused: it is an ordinary spare now, taken back for the next request, and b's stays
    g.unused(a, 0, 64 * PAGE);
    let r = g.request(&mut k, &mut c, &mut f, 0, others[0], 0, PAGE, false);
    assert!(matches!(r, Answer::Granted(_)), "{r:?}");
    assert_eq!(k.granted(a), 0, "a's grant was taken back");
    assert_eq!(k.granted(b), granted.1, "b's fresh grant is still there");
}

/// T394: a request that finds the volume short of blocks that another writer's fresh grant holds is refused for the budget (it asks `MakeRoom`), not for space, and no record is written to make room.
#[test]
fn a_shortage_of_blocks_that_a_fresh_grant_holds_is_the_budget_and_writes_nothing() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let b = open_file(&mut c, &mut k, &mut f, "b");
    assert!(matches!(
        g.request(&mut k, &mut c, &mut f, 0, a, 0, 256 * PAGE, false),
        Answer::Granted(n) if n >= 64
    ));
    for _ in 0..100 {
        assert_eq!(
            g.request(&mut k, &mut c, &mut f, 0, b, 0, 64 * PAGE, false),
            Answer::Refused(status::BUDGET)
        );
    }
    assert_eq!((k.revokes, k.begins), (0, 0));
}

/// T394: a `MakeRoom` that finds the room held by another writer's fresh grant waits (it names that record), is not ended by a pass that has nothing to write, and is answered, with one record at most,
/// when the kernel says the grant went unused.
#[test]
fn a_room_waits_for_a_fresh_grant_and_is_answered_when_it_goes_unused() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let b = open_file(&mut c, &mut k, &mut f, "b");
    let w = open_file(&mut c, &mut k, &mut f, "w");
    for n in [a, b] {
        assert_eq!(
            g.request(&mut k, &mut c, &mut f, 0, n, 0, 64 * PAGE, false),
            Answer::Granted(64)
        );
    }
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        7,
        w,
        (Some(0), 200 * PAGE),
        Why::Budget,
    );
    for _ in 0..3 {
        let _ = pass(&mut g, &mut k, &mut c, &mut f);
        assert!(
            g.take_done().is_empty(),
            "it waits while the grants are fresh"
        );
    }
    g.unused(a, 0, 64 * PAGE);
    g.serve_held(&mut k, &mut c, &mut f, 0);
    let done = g.take_done();
    assert_eq!(done.len(), 1);
    let (allowed, _) = done[0].result.unwrap();
    assert!(
        allowed > 0 && allowed <= 64 * PAGE,
        "{allowed}: one record at most"
    );
    assert_eq!(k.granted(b), 64, "b's fresh grant was not touched");
}

/// T394: a `MakeRoom` grant is one record at most, however much room there is and however much was asked.
#[test]
fn a_room_grant_is_one_record_at_most() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(128));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let w = open_file(&mut c, &mut k, &mut f, "w");
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, a, 0, 2 * PAGE, false),
        Answer::Granted(64)
    );
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        7,
        w,
        (Some(0), 200 * PAGE),
        Why::Budget,
    );
    g.serve_held(&mut k, &mut c, &mut f, 0);
    let done = g.take_done();
    assert_eq!(done.len(), 1);
    let (allowed, _) = done[0].result.unwrap();
    assert!(allowed > 0 && allowed <= 64 * PAGE, "{allowed}");
    assert!(k.granted(w) <= 64);
}

/// T394, B1: a client that calls `MakeRoom` over and over and never writes holds nothing: the grants it was given are spares, and another file's request is answered by taking them back.
#[test]
fn eight_room_calls_that_never_write_pin_nothing_and_another_files_request_is_answered() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let w = open_file(&mut c, &mut k, &mut f, "w");
    for tag in 0..8u64 {
        g.make_room(
            &mut k,
            &mut c,
            &mut f,
            0,
            tag,
            a,
            (Some(tag * 64 * PAGE), 64 * PAGE),
            Why::Budget,
        );
        let _ = pass(&mut g, &mut k, &mut c, &mut f);
    }
    let done = g.take_done();
    assert_eq!(done.len(), 8, "every room call was answered");
    assert!(k.granted(a) > 0, "a holds the grants it was given");
    let r = g.request(&mut k, &mut c, &mut f, 0, w, 0, 64 * PAGE, false);
    assert!(matches!(r, Answer::Granted(n) if n > 0), "{r:?}");
    assert!(g.dirty_pages() <= 128);
}

/// T394, B1: a `MakeRoom` that is parked (waits for a pass) when its client dies is dropped by `forget` and leaves nothing: no record is held for it.
#[test]
fn a_room_call_dropped_while_parked_leaves_nothing() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let w = open_file(&mut c, &mut k, &mut f, "w");
    let b = open_file(&mut c, &mut k, &mut f, "b");
    for n in [a, b] {
        assert_eq!(
            g.request(&mut k, &mut c, &mut f, 0, n, 0, 64 * PAGE, false),
            Answer::Granted(64)
        );
    }
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        7,
        w,
        (Some(0), 64 * PAGE),
        Why::Budget,
    );
    assert_eq!(g.rooms(), 1, "parked behind the fresh grants");
    g.forget(&mut f, w);
    g.serve_held(&mut k, &mut c, &mut f, 0);
    let done = g.take_done();
    assert!(done.iter().all(|d| d.tag == 7), "{} answered", done.len());
    assert_eq!(g.rooms(), 0);
    assert_eq!(k.granted(w), 0, "nothing was granted to the parked client");
}

/// T394, S2: only the pages asked for are fresh: two writers of one byte each, granted a record of 64 pages apiece (the limit is 128), hold one page each, and a third file's request takes the tails back.
#[test]
fn two_one_byte_writers_do_not_hold_the_whole_limit() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let ids: Vec<NodeId> = (0..3)
        .map(|i| open_file(&mut c, &mut k, &mut f, &format!("w{i}")))
        .collect();
    for n in &ids[..2] {
        assert_eq!(
            g.request(&mut k, &mut c, &mut f, 0, *n, 0, 1, false),
            Answer::Granted(64)
        );
    }
    assert_eq!(g.dirty_pages(), 128);
    let r = g.request(&mut k, &mut c, &mut f, 0, ids[2], 0, 64 * PAGE, false);
    assert!(matches!(r, Answer::Granted(n) if n > 0), "{r:?}");
    // (the oldest tail went, as far as the room needed, and the asked page stays with its writer)
    assert_eq!(k.granted(ids[0]), 1);
    assert!(k.granted(ids[1]) >= 1);
}

/// T394, S1: a fault is held, never refused or ended, while the shortage is another writer's fresh grant; it is granted when the kernel says that grant went unused.
#[test]
fn a_fault_is_held_while_a_fresh_grant_holds_the_room_and_granted_when_it_goes_unused() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let w = open_file(&mut c, &mut k, &mut f, "w");
    assert!(matches!(
        g.request(&mut k, &mut c, &mut f, 0, a, 0, 256 * PAGE, false),
        Answer::Granted(n) if n >= 64
    ));
    for _ in 0..50 {
        assert_eq!(
            g.request(&mut k, &mut c, &mut f, 0, w, 0, PAGE, true),
            Answer::Held
        );
        g.serve_held(&mut k, &mut c, &mut f, 0);
    }
    assert_eq!(g.held(), 1, "one entry: the fault is held once");
    assert!(k.grant_failures.is_empty(), "no refusal reached the kernel");
    g.unused(a, 0, 256 * PAGE);
    g.serve_held(&mut k, &mut c, &mut f, 0);
    assert_eq!(g.held(), 0);
    assert!(k.granted(w) > 0, "the fault was granted");
}

/// T394, S1: a second writer of the same file is refused with `BUDGET`, not `NO_SPACE`, when the blocks are held by the file's own fresh grant.
#[test]
fn a_second_writer_of_one_file_meets_budget_not_no_space_over_its_own_fresh_grant() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let Answer::Granted(n) = g.request(&mut k, &mut c, &mut f, 0, a, 0, 256 * PAGE, false) else {
        panic!("a is granted what fits")
    };
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, a, 300 * PAGE, 64 * PAGE, false),
        Answer::Refused(status::BUDGET),
        "{n} pages are fresh"
    );
}

/// T394, S5: a fresh record in the middle of a file that is dirty already: the pager looks at the end of the file when it makes the grant, so the writer's first store is told (the notice is owed).
#[test]
fn a_store_into_a_fresh_record_of_a_file_dirty_already_is_told() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let x = open_file(&mut c, &mut k, &mut f, "x");
    let page = vec![1u8; PAGE as usize];
    // (the file has 10 pages and the last one is dirty, told)
    app_write(&mut g, &mut k, &mut c, &mut f, x, 9 * PAGE, &page).unwrap();
    assert!(k.vmos[&x].content >= 10 * PAGE);
    k.notices.clear();
    // (a grant for page 2, in the middle)
    assert!(matches!(
        g.request(&mut k, &mut c, &mut f, 0, x, 2 * PAGE, PAGE, false),
        Answer::Granted(_)
    ));
    assert!(k.write(x, 2 * PAGE, &page));
    assert_eq!(k.notices, vec![x], "the store is told");
}

/// T394, the volume variant of the suite's two-writer test, on the host: two writers of 500 pages each in pieces of 16 pages through a limit of 128 pages on a volume of 1536 blocks (the rig's 6 MiB), in
/// random interleavings. A write that is granted part of its range stores that part and ends short, as the kernel's does; a refusal for the budget is a `MakeRoom` that the writer waits for (the passes and the
/// other writer go on meanwhile) and that is answered in time; no writer is ever told `NO_SPACE`.
#[test]
fn two_writers_of_500_pages_on_a_small_volume_are_never_refused_for_space() {
    for seed in 1..=60u64 {
        let mut f = fs(1536);
        let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
        let ids = [
            open_file(&mut c, &mut k, &mut f, "a"),
            open_file(&mut c, &mut k, &mut f, "b"),
        ];
        let page = vec![3u8; PAGE as usize];
        let mut next = [0u64; 2];
        let mut room: [Option<u64>; 2] = [None, None];
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut tag = 0u64;
        let mut guard = 0;
        while next.iter().any(|n| *n < 500) {
            guard += 1;
            assert!(
                guard < 20_000,
                "seed {seed}: no progress: next {next:?} room {room:?}"
            );
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            // (the server: a step of the pass now and then, the queue served, the answers taken)
            if rng % 3 == 0 {
                let _ = pass(&mut g, &mut k, &mut c, &mut f);
            }
            g.serve_held(&mut k, &mut c, &mut f, 0);
            for d in g.take_done() {
                for r in room.iter_mut() {
                    if *r == Some(d.tag) {
                        assert!(
                            d.result.is_ok(),
                            "seed {seed}: a room call ended with {:?}",
                            d.result
                        );
                        // (the writer's library goes on only while bytes were allowed or written back, `Room::after`: an answer of (0, 0) fails the write with the budget's refusal)
                        assert!(
                            matches!(d.result, Ok((a, w)) if a > 0 || w > 0),
                            "seed {seed}: a room call was answered with nothing allowed and nothing written: {:?}",
                            d.result
                        );
                        *r = None;
                    }
                }
            }
            let w = ((rng >> 20) % 2) as usize;
            if next[w] >= 500 || room[w].is_some() {
                continue;
            }
            // (one piece of up to 16 pages: each page asked for, and stored when it is granted)
            let mut stored = 0;
            while stored < 16 && next[w] < 500 {
                match app_write(
                    &mut g,
                    &mut k,
                    &mut c,
                    &mut f,
                    ids[w],
                    next[w] * PAGE,
                    &page,
                ) {
                    Ok(()) => {
                        next[w] += 1;
                        stored += 1;
                    }
                    Err(st) if st == status::BUDGET => {
                        tag += 1;
                        room[w] = Some(tag);
                        g.make_room(
                            &mut k,
                            &mut c,
                            &mut f,
                            0,
                            tag,
                            ids[w],
                            (Some(next[w] * PAGE), 16 * PAGE),
                            Why::Budget,
                        );
                        break;
                    }
                    Err(st) => panic!(
                        "seed {seed}: writer {w} at page {} was refused with {st}",
                        next[w]
                    ),
                }
            }
        }
    }
}

/// T394 (round 4, B1): a range notice (`UNUSED`: a stream write that ended) drops **no** held request, and a fault notice (`UNUSED_FAULT`) drops the one held for exactly its key and no other: the other faults'
/// threads are still waiting and must be granted when the room is there (scenario 1: another file's write interrupted; scenario 2: a notice for a key beside the held one).
#[test]
fn a_notice_drops_only_the_fault_held_for_its_own_key_and_the_live_waiter_is_granted() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let w = open_file(&mut c, &mut k, &mut f, "w");
    assert!(matches!(
        g.request(&mut k, &mut c, &mut f, 0, a, 0, 256 * PAGE, false),
        Answer::Granted(_)
    ));
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, w, 5 * PAGE, PAGE, true),
        Answer::Held
    );
    // (scenario 1: a stream write of the same file, waiting 0..16, is interrupted: a range notice over the held page)
    g.unused(w, 0, 16 * PAGE);
    assert_eq!(g.held(), 1, "a range notice drops no held request");
    // (scenario 2: the last waiter of another key of the file is gone: its notice names that key)
    g.gone(w, 6 * PAGE, PAGE);
    assert_eq!(g.held(), 1, "a notice for another key drops nothing");
    // (the writer that held the room is told to have gone: the live waiter is granted)
    g.unused(a, 0, 256 * PAGE);
    g.serve_held(&mut k, &mut c, &mut f, 0);
    assert_eq!(g.held(), 0);
    assert!(k.granted(w) > 0, "the thread that still waits is granted");
}

/// T394 (the review, B1a): a fault held in the server whose thread is gone (the kernel's notice for it follows its request) is dropped: no grant is made for it later, which would be a fresh record for nobody.
#[test]
fn a_held_fault_whose_thread_is_gone_is_dropped_by_the_notice_and_never_granted() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let w = open_file(&mut c, &mut k, &mut f, "w");
    assert!(matches!(
        g.request(&mut k, &mut c, &mut f, 0, a, 0, 256 * PAGE, false),
        Answer::Granted(_)
    ));
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, w, 5 * PAGE, PAGE, true),
        Answer::Held
    );
    assert_eq!(g.held(), 1);
    // (the faulting thread is killed and it was the last waiter of its key: the notice names the key the fault asked for)
    g.gone(w, 5 * PAGE, PAGE);
    assert_eq!(g.held(), 0, "the held fault is dropped");
    g.unused(a, 0, 256 * PAGE);
    g.serve_held(&mut k, &mut c, &mut f, 0);
    assert_eq!(
        k.granted(w),
        0,
        "nothing is granted for a thread that is gone"
    );
}

/// T394 (B1 and round 4, B2): the shortage is of blocks, not of the limit. Writers hold the volume's room in fresh grants until one is refused (it asks for room and names those records); every grant goes unused
/// (the notices); before the room is looked at again other writers are granted what the volume has (fresh records made after the room arrived). **The room names the records that hold the room now, in place, and
/// keeps waiting for them: it is never answered with nothing allowed** (the client would fail a live writer on that answer). When those go unused too, it is granted.
#[test]
fn a_room_whose_named_record_is_gone_names_the_fresh_grants_that_hold_the_room_now_and_waits_for_them(
) {
    let mut f = fs(800);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let first: Vec<NodeId> = (0..12)
        .map(|i| open_file(&mut c, &mut k, &mut f, &format!("a{i}")))
        .collect();
    let later: Vec<NodeId> = (0..12)
        .map(|i| open_file(&mut c, &mut k, &mut f, &format!("b{i}")))
        .collect();
    let w = open_file(&mut c, &mut k, &mut f, "w");
    let mut held = Vec::new();
    for n in &first {
        match g.request(&mut k, &mut c, &mut f, 0, *n, 0, 64 * PAGE, false) {
            Answer::Granted(_) => held.push(*n),
            a => panic!("{a:?}: the volume was not filled"),
        }
        // (until one is refused for what the fresh grants hold)
        if let Answer::Refused(st) = g.request(&mut k, &mut c, &mut f, 0, w, 0, 64 * PAGE, false) {
            assert_eq!(st, status::BUDGET);
            break;
        }
    }
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        1,
        w,
        (Some(0), 64 * PAGE),
        Why::Budget,
    );
    assert_eq!(g.rooms(), 1, "it waits for the fresh grants");
    for n in &held {
        g.unused(*n, 0, 64 * PAGE);
    }
    let mut made = Vec::new();
    for n in &later {
        if matches!(
            g.request(&mut k, &mut c, &mut f, 0, *n, 0, 64 * PAGE, false),
            Answer::Granted(_)
        ) {
            made.push(*n);
        }
    }
    assert!(!made.is_empty(), "no later grant was made");
    g.serve_held(&mut k, &mut c, &mut f, 0);
    assert_eq!(
        g.rooms(),
        1,
        "the room waits for the grants that hold it now, and is not answered with nothing allowed"
    );
    assert!(g.take_done().is_empty());
    for n in &made {
        g.unused(*n, 0, 64 * PAGE);
    }
    g.serve_held(&mut k, &mut c, &mut f, 0);
    assert_eq!(g.rooms(), 0, "and is served when they go");
    let done = g.take_done();
    assert!(
        matches!(done[..], [ref d] if matches!(d.result, Ok((n, _)) if n > 0)),
        "{:?}",
        done.iter().map(|d| d.result).collect::<Vec<_>>()
    );
}

/// T394 (the review, B1): a room that is waiting does not wait for a fresh record made after it arrived: when what it named is gone and a grant made since holds the room, it is answered at once (nothing allowed, the writer asks again).
#[test]
fn a_room_does_not_wait_for_a_fresh_grant_made_after_it_arrived() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(32));
    let z = open_file(&mut c, &mut k, &mut f, "z");
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let w = open_file(&mut c, &mut k, &mut f, "w");
    let page = vec![1u8; PAGE as usize];
    // (z fills the limit with dirty pages, w is refused and asks for room: it names z's record)
    let mut at = 0;
    while app_write(&mut g, &mut k, &mut c, &mut f, z, at * PAGE, &page).is_ok() {
        at += 1;
        assert!(at < 1000);
    }
    assert!(matches!(
        g.request(&mut k, &mut c, &mut f, 0, w, 0, 8 * PAGE, false),
        Answer::Refused(st) if st == status::BUDGET
    ));
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        1,
        w,
        (Some(0), 8 * PAGE),
        Why::Budget,
    );
    assert_eq!(g.rooms(), 1, "it waits for z's records");
    // (the pass writes z's records, and before the room is looked at again a grant is made for a writer that never stores: an orphan)
    g.begin_pass();
    loop {
        match g.step(&mut k, &mut c, &mut f, 0) {
            Step::Idle => break,
            _ => {
                if g.rooms() == 1 && g.stats().granted_pages > 0 && k.granted(a) == 0 {
                    // (the first record is written: the orphan arrives)
                    let _ = g.request(&mut k, &mut c, &mut f, 0, a, 0, 256 * PAGE, false);
                }
            }
        }
    }
    g.serve_held(&mut k, &mut c, &mut f, 0);
    assert_eq!(g.rooms(), 0, "the room is not parked on the orphan");
    let done = g.take_done();
    assert_eq!(done.len(), 1);
    assert!(
        matches!(&done[0].result, Ok(_) | Err(RoomError::Status(_))),
        "{:?}",
        done[0].result
    );
}

/// T394 (the review, S1): the writer's own partly stored records are written for room, when they do not meet the pages it asks for now: a request on a small volume is never refused while its own file holds the room in
/// records it has stored into (the old rule, which wrote an own record only when every page of it was dirty, told the writer `NO_SPACE` at 400 blocks with the volume half free).
#[test]
fn a_writers_own_partly_stored_records_are_written_for_room_not_refused_as_no_space() {
    for blocks in (240..900).step_by(20) {
        let mut f = fs(blocks);
        let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
        let x = open_file(&mut c, &mut k, &mut f, "x");
        let page = vec![1u8; PAGE as usize];
        // (records of up to 64 pages with 16 pages stored in each)
        for rec in 0..12u64 {
            let at = rec * 64;
            let a = g.request(&mut k, &mut c, &mut f, 0, x, at * PAGE, 64 * PAGE, false);
            let Answer::Granted(n) = a else {
                panic!("{blocks} blocks, record {rec}: {a:?}, with its own stored records holding the room")
            };
            for i in 0..n.min(16) {
                assert!(k.write(x, (at + i) * PAGE, &page));
            }
        }
    }
}

/// T394 (the rig, the volume variant): the last resort before `NO_SPACE`: the writer's own partly stored record that lies in the pages it asks for now is written too, when nothing else frees the room (the rig
/// refused 237 pages from page 64 with a record of pages 16..76 and one of 100..136 holding 1074 of 1536 blocks).
#[test]
fn a_writers_own_partly_stored_record_in_the_asked_pages_is_written_as_the_last_resort() {
    let page = vec![1u8; PAGE as usize];
    let mut bad = Vec::new();
    for blocks in (300..900).step_by(10) {
        let mut f = fs(blocks);
        let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
        let x = open_file(&mut c, &mut k, &mut f, "x");
        let Answer::Granted(n) = g.request(&mut k, &mut c, &mut f, 0, x, 0, 64 * PAGE, false)
        else {
            continue;
        };
        for i in 0..n.min(16) {
            assert!(k.write(x, i * PAGE, &page));
        }
        // (the writer asks again from the first page it has not stored, for as much as it has left)
        let a = g.request(&mut k, &mut c, &mut f, 0, x, 16 * PAGE, 40 * PAGE, false);
        if a == Answer::Refused(status::NO_SPACE) {
            bad.push(blocks);
        }
    }
    assert!(bad.is_empty(), "refused for space at {bad:?}");
}

/// A volume whose writes all fail for a file of more than a page (the quota of the file system's memory stands for a disk that refuses what is written back): `blocks` of room, as `fs`.
fn failing_fs(blocks: u64) -> Fs<MemDevice> {
    let mut d = MemDevice::new(blocks);
    mkfs(&mut d, [9; 16], "cache").unwrap();
    Fs::open(
        mount(d).unwrap(),
        Limits {
            max_bytes: PAGE as usize,
            ..limits()
        },
    )
    .unwrap()
}

/// T394 (round 4, S1): a failing disk does not park a `MakeRoom` for ever. Three files hold dirty pages that cannot be written; a fourth writer is refused, asks for room and names them; the request's own writes
/// (a failed write is not counted against the bound, and a file whose write failed is not tried again in it) and the pass's both fail; the room ends with the disk's error when the pass has nothing more to try.
#[test]
fn a_failing_disk_ends_a_room_with_its_error_and_does_not_park_it_for_ever() {
    let mut f = failing_fs(700);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let files: Vec<NodeId> = (0..3)
        .map(|i| open_file(&mut c, &mut k, &mut f, &format!("d{i}")))
        .collect();
    let w = open_file(&mut c, &mut k, &mut f, "w");
    let page = vec![1u8; PAGE as usize];
    for n in &files {
        // (each stores what it was granted, so that its record cannot be written: a file of more than a page is refused)
        let Answer::Granted(got) = g.request(&mut k, &mut c, &mut f, 0, *n, 0, 20 * PAGE, false)
        else {
            panic!("a grant was expected")
        };
        for i in 0..got.min(20) {
            assert!(k.write(*n, i * PAGE, &page));
        }
    }
    let a = g.request(&mut k, &mut c, &mut f, 0, w, 0, 40 * PAGE, false);
    assert!(
        !matches!(a, Answer::Granted(_)),
        "the volume is short and nothing can be written: {a:?}"
    );
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        1,
        w,
        (Some(0), 40 * PAGE),
        Why::Budget,
    );
    for _ in 0..3 {
        let _ = pass(&mut g, &mut k, &mut c, &mut f);
        g.serve_held(&mut k, &mut c, &mut f, 0);
    }
    assert_eq!(g.rooms(), 0, "the room is not parked for ever");
    let done = g.take_done();
    assert!(
        matches!(&done[..], [d] if d.result.is_err()),
        "it ends with the disk's error: {:?}",
        done.iter().map(|d| d.result).collect::<Vec<_>>()
    );
}

/// T394 (round 4, S2): a fault held because its request stopped at its bound (a record is left to write) wants a pass **now**: under the test setting that stops the commit tick's pass (`LAZY_WRITEBACK`) nothing
/// else would start one, and the fault would wait for ever.
#[test]
fn a_fault_held_for_a_record_the_bound_left_unwritten_wants_a_pass() {
    let page = vec![1u8; PAGE as usize];
    let mut f = fs(400);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    g.set_lazy(true);
    let x = open_file(&mut c, &mut k, &mut f, "x");
    let w = open_file(&mut c, &mut k, &mut f, "w");
    let Answer::Granted(n) = g.request(&mut k, &mut c, &mut f, 0, x, 0, 30 * PAGE, false) else {
        panic!("a grant was expected")
    };
    for i in 0..n.min(30) {
        assert!(k.write(x, i * PAGE, &page));
    }
    g.set_promise_writes(0);
    assert!(!g.wants_writeback());
    let a = g.request(&mut k, &mut c, &mut f, 0, w, 100 * PAGE, 30 * PAGE, true);
    assert_eq!(
        a,
        Answer::Held,
        "the fault is held: a record is left to write"
    );
    assert!(g.wants_writeback(), "and a pass is wanted at once");
}

/// T394 (the review, S2): a request writes at most `promise_writes` records on its own path (a transaction each, no yield), and when it stops at that with records left it is refused for the budget, never `NO_SPACE`:
/// the pass, which yields between records, writes the rest. With the bound at none a request that the file system cannot promise for is `BUDGET`, and with the bound as it is the same request is granted.
#[test]
fn a_request_stopped_at_its_bound_is_refused_for_the_budget_and_not_for_space() {
    let page = vec![1u8; PAGE as usize];
    let run = |writes: usize| {
        let mut f = fs(400);
        let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
        let x = open_file(&mut c, &mut k, &mut f, "x");
        g.set_promise_writes(writes);
        let a = g.request(&mut k, &mut c, &mut f, 0, x, 0, 64 * PAGE, false);
        let Answer::Granted(n) = a else {
            panic!("{a:?}")
        };
        for i in 0..n.min(16) {
            assert!(k.write(x, i * PAGE, &page));
        }
        let before = g.stats().transactions;
        let a = g.request(&mut k, &mut c, &mut f, 0, x, 64 * PAGE, 64 * PAGE, false);
        (a, g.stats().transactions - before)
    };
    let (a, wrote) = run(0);
    assert_eq!(a, Answer::Refused(status::BUDGET), "stopped at the bound");
    assert_eq!(wrote, 0);
    let (a, wrote) = run(doofs::grants::PROMISE_WRITES);
    assert!(matches!(a, Answer::Granted(_)), "{a:?}");
    assert!(wrote <= doofs::grants::PROMISE_WRITES as u64 + 1, "{wrote}");
}

/// T394 (the review, S3): a dirty query that fails says nothing about a fresh record: the tail trim is not made on it.
#[test]
fn a_failing_dirty_query_does_not_trim_a_fresh_records_tail() {
    let mut f = fs(4000);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(64));
    let ids: Vec<NodeId> = (0..3)
        .map(|i| open_file(&mut c, &mut k, &mut f, &format!("w{i}")))
        .collect();
    // (two one-byte requests: a record of 64 pages each, one page of it asked for, 63 of spare tail; the limit of 128 is reached)
    for n in &ids[..2] {
        assert_eq!(
            g.request(&mut k, &mut c, &mut f, 0, *n, 0, 1, false),
            Answer::Granted(64)
        );
    }
    let before = (k.granted(ids[0]), k.granted(ids[1]));
    k.fail_dirty = true;
    let r = g.request(&mut k, &mut c, &mut f, 0, ids[2], 0, 64 * PAGE, false);
    k.fail_dirty = false;
    assert!(
        !matches!(r, Answer::Granted(_)),
        "nothing was taken back, so nothing is granted: {r:?}"
    );
    assert_eq!(
        (k.granted(ids[0]), k.granted(ids[1])),
        before,
        "the tails were not taken back on a failed query"
    );
}

/// T394 (the review, S5): a held fault that is served again and held again goes back to the front as it was: the queue behind it (a `MakeRoom`) is not reordered.
#[test]
fn a_fault_held_again_keeps_the_front_of_the_queue() {
    let mut f = fs(1536);
    let (mut k, mut c, mut g) = (Kernel::default(), Cache::new(None), Grants::new(10_000));
    let a = open_file(&mut c, &mut k, &mut f, "a");
    let w = open_file(&mut c, &mut k, &mut f, "w");
    let v = open_file(&mut c, &mut k, &mut f, "v");
    assert!(matches!(
        g.request(&mut k, &mut c, &mut f, 0, a, 0, 256 * PAGE, false),
        Answer::Granted(_)
    ));
    assert_eq!(
        g.request(&mut k, &mut c, &mut f, 0, w, 0, PAGE, true),
        Answer::Held
    );
    g.make_room(
        &mut k,
        &mut c,
        &mut f,
        0,
        7,
        v,
        (Some(0), PAGE),
        Why::Budget,
    );
    for _ in 0..5 {
        g.serve_held(&mut k, &mut c, &mut f, 0);
        assert_eq!((g.held(), g.rooms()), (1, 1), "the queue is as it was");
        assert!(g.take_done().is_empty(), "the room behind the fault waits");
    }
    assert_eq!(g.held_pages(), vec![(w, 0)]);
    g.unused(a, 0, 256 * PAGE);
    g.serve_held(&mut k, &mut c, &mut f, 0);
    assert_eq!((g.held(), g.rooms()), (0, 0));
    assert!(k.granted(w) > 0);
}
