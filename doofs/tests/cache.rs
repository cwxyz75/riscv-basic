//! `fsd`'s page cache (T316, T317; `doofs::cache`) against a fake of the kernel's pager and the real file system on a memory disk: a page supplied
//! once per request with the file's bytes, a mapping that reads what `read` reads after every write and resize, only the oldest clean pages dropped
//! to stay within the cap, a refused shrink that changes nothing, a page the kernel dropped asked for again; and the dirty pages of a shared writable
//! mapping: written back to the file (begin, read, `Fs::write`, done), written again when stored to meanwhile, kept (never dropped) until then, and
//! never lost to a protocol write or a truncate. The random test keeps the rules of the module's header after every step; mutation checks of it are
//! in `docs/reference/TEST-TOOLS.md`.

use doofs::cache::{
    pages_for, Cache, OpError, PagerError, Pages, Patch, Served, Source, KEPT, OUT_OF_RANGE, PAGE,
    PENDING,
};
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
enum St {
    Clean,
    Dirty,
    Transit,
}

/// What the kernel does with a pager's VMO, by its rules: a page is there once supplied (a supply of a page already there is left as it is and
/// counted), a touch of a missing page is a request once however often it is made, a store through a mapping makes a page dirty, a writeback's
/// begin puts dirty pages in transit and its done makes the ones still in transit clean, a decommit drops the clean pages and keeps the others
/// (answering `KEPT`), a resize drops what is past the new end. A pager's VMO here is RESIZABLE.
#[derive(Default)]
struct Kernel {
    vmos: BTreeMap<NodeId, Vmo>,
    pending: BTreeSet<(NodeId, u64)>,
    queue: Vec<(NodeId, u64)>,
    supplies: u64,
    wasted: u64,
    failed: Vec<(NodeId, u64, i32)>,
    refuse_decommit: bool,
    /// A store that lands right after the next read of that page (the page is in transit: it goes dirty again): (node, page, offset in it, byte).
    race_after_read: Option<(NodeId, u64, usize, u8)>,
    /// A store that lands just before the next decommit of that page (after the writeback, before the invalidation).
    race_before_decommit: Option<(NodeId, u64, usize, u8)>,
    /// The files a page of which went dirty by a store since the pager last heard: the kernel's WRITEBACK notices (IOL3: the server notes the file when it
    /// reads them off its channel, `Cache::note_dirty`).
    notices: BTreeSet<NodeId>,
    /// The race that happened, for the model.
    fired: Option<(NodeId, u64, usize, u8)>,
    begins: u64,
    /// IOL3: the calls the visit counts are taken from.
    decommits: u64,
    dirty_queries: u64,
    /// The next supplies the job refuses, each with this status (nothing moves).
    refuse_supplies: Vec<i32>,
    /// A child of the VMO exists (a private mapping): the kernel refuses to shrink it.
    has_child: bool,
    /// A child has existed at some time (the VMO may be longer than the file until a change finds it free to shrink).
    ever_child: bool,
}

#[derive(Default)]
struct Vmo {
    pages: u64,
    data: BTreeMap<u64, Vec<u8>>,
    state: BTreeMap<u64, St>,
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
    /// The kernel drops a clean page without telling anyone (OD236). A dirty page is never dropped.
    fn drop_page(&mut self, node: NodeId, page: u64) {
        if let Some(v) = self.vmos.get_mut(&node) {
            if v.state.get(&page) == Some(&St::Clean) {
                v.data.remove(&page);
                v.state.remove(&page);
            }
        }
    }
    /// A store through a mapping of a page that is there: its bytes change and the page is dirty.
    fn store(&mut self, node: NodeId, page: u64, off: usize, byte: u8) {
        let v = self.vmos.get_mut(&node).unwrap();
        v.data
            .get_mut(&page)
            .expect("a store to a page that is there")[off] = byte;
        v.state.insert(page, St::Dirty);
        self.notices.insert(node);
    }
    fn state(&self, node: NodeId, page: u64) -> Option<St> {
        self.vmos[&node].state.get(&page).copied()
    }
    fn dirty_pages(&self, node: NodeId) -> Vec<u64> {
        self.vmos
            .get(&node)
            .into_iter()
            .flat_map(|v| v.state.iter())
            .filter(|(_, &s)| s != St::Clean)
            .map(|(&p, _)| p)
            .collect()
    }
}

impl Pages for Kernel {
    fn create(&mut self, node: NodeId, pages: u64) -> Result<(), PagerError> {
        assert!(pages >= 1, "a VMO has a page at least");
        self.vmos.insert(
            node,
            Vmo {
                pages,
                ..Vmo::default()
            },
        );
        Ok(())
    }
    fn resize(&mut self, node: NodeId, pages: u64) -> Result<(), PagerError> {
        assert!(pages >= 1, "a VMO has a page at least");
        let v = self.vmos.get_mut(&node).unwrap();
        if self.has_child && pages < v.pages {
            return Err(PagerError(doofs::cache::BAD_STATE));
        }
        v.pages = pages;
        v.data.retain(|&p, _| p < pages);
        v.state.retain(|&p, _| p < pages);
        Ok(())
    }
    fn supply(&mut self, node: NodeId, page: u64, data: &[u8]) -> Result<(), PagerError> {
        if !self.refuse_supplies.is_empty() {
            return Err(PagerError(self.refuse_supplies.remove(0)));
        }
        assert!(!data.is_empty() && (data.len() as u64).is_multiple_of(PAGE));
        let v = self.vmos.get_mut(&node).unwrap();
        for (page, data) in (page..).zip(data.chunks(PAGE as usize)) {
            assert!(page < v.pages, "a supply inside the VMO");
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
        if let Some((n, p, off, byte)) = self.race_before_decommit {
            if n == node && p >= page && p < page + count && self.vmos[&n].data.contains_key(&p) {
                self.race_before_decommit = None;
                self.store(n, p, off, byte);
                self.fired = Some((n, p, off, byte));
            }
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
    fn dirty_runs(
        &mut self,
        node: NodeId,
        page: u64,
        count: u64,
    ) -> Result<Vec<(u64, u64)>, PagerError> {
        self.dirty_queries += 1;
        assert!(page + count <= self.vmos[&node].pages, "inside the VMO");
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for p in page..page + count {
            if self.state(node, p) == Some(St::Dirty) {
                match runs.last_mut() {
                    Some((a, n)) if *a + *n == p => *n += 1,
                    _ => runs.push((p, 1)),
                }
            }
        }
        Ok(runs)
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
    fn writeback_done(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        let v = self.vmos.get_mut(&node).unwrap();
        let mut n = 0;
        for p in page..page + count {
            if v.state.get(&p) == Some(&St::Transit) {
                v.state.insert(p, St::Clean);
                n += 1;
            }
        }
        Ok(n)
    }
    fn read_page(&mut self, node: NodeId, page: u64) -> Result<Vec<u8>, PagerError> {
        let st = self.state(node, page);
        assert!(
            matches!(st, Some(St::Dirty | St::Transit)),
            "fsd reads only a page the kernel keeps, not page {page} ({st:?})"
        );
        let d = self.vmos[&node].data[&page].clone();
        if let Some((n, p, off, byte)) = self.race_after_read {
            if (n, p) == (node, page) {
                self.race_after_read = None;
                self.store(n, p, off, byte);
                self.fired = Some((n, p, off, byte));
            }
        }
        Ok(d)
    }
    fn write_bytes(&mut self, node: NodeId, offset: u64, data: &[u8]) -> Result<(), PagerError> {
        let page = offset / PAGE;
        let st = self.state(node, page);
        assert!(
            matches!(st, Some(St::Dirty | St::Transit)),
            "fsd stores only into a page the kernel keeps, not page {page} ({st:?})"
        );
        let at = (offset % PAGE) as usize;
        assert!(at + data.len() <= PAGE as usize, "inside one page");
        let v = self.vmos.get_mut(&node).unwrap();
        v.data.get_mut(&page).unwrap()[at..at + data.len()].copy_from_slice(data);
        v.state.insert(page, St::Dirty);
        Ok(())
    }
}

/// The server's commit: it has read the kernel's notices off the pager's channel (`note_dirty` for each), then `writeback_all`.
fn hear_and_writeback_all(
    c: &mut Cache,
    k: &mut Kernel,
    f: &mut Fs<MemDevice>,
) -> Result<u64, OpError> {
    for n in std::mem::take(&mut k.notices) {
        c.note_dirty(n);
    }
    c.writeback_all(k, f)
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
    assert_eq!(k.vmos[&id].pages, 1, "a VMO has a page at least");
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
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 12_000).unwrap();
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
    assert_eq!(all(&mut f, id), data, "and the file says the same");
    // a write that grows the file: the VMO grows with it and the old last page is rewritten
    let tail = vec![0x11; 9000];
    assert_eq!(c.write(&mut k, &mut f, id, 11_000, &tail), Ok(9000));
    data.resize(11_000, 0);
    data.extend_from_slice(&tail);
    assert_eq!(c.pages(id), Some(pages_for(data.len() as u64)));
    assert_eq!(k.vmos[&id].pages, pages_for(data.len() as u64));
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
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 5 * 4096).unwrap();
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
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 10_000).unwrap();
    for page in 0..3 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    assert_eq!(c.set_size(&mut k, &mut f, id, 5000), Ok(()));
    data.truncate(5000);
    assert_eq!(c.pages(id), Some(2));
    assert_eq!(k.vmos[&id].pages, 2, "the VMO was shrunk with the file");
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
    assert_eq!(k.vmos[&id].pages, 3);
    for page in 0..3 {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page)),
            "page {page}"
        );
    }
    // to nothing: no pages (the VMO keeps one), and a touch is a fault
    assert_eq!(c.set_size(&mut k, &mut f, id, 0), Ok(()));
    assert_eq!(c.held(id), Vec::<u64>::new());
    assert_eq!(k.vmos[&id].pages, 1);
    assert_eq!(read_page(&mut c, &mut k, &mut f, id, 0), None);
}

#[test]
fn the_vmo_follows_the_files_size_whatever_the_file_does() {
    let (mut f, id, _) = setup(10_000);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 10_000).unwrap();
    assert_eq!(k.vmos[&id].pages, 3);
    for (len, pages, vmo) in [
        (100u64, 1u64, 1u64),
        (20_000, 5, 5),
        (0, 0, 1),
        (200 * PAGE, 200, 200),
        (PAGE, 1, 1),
    ] {
        assert_eq!(c.set_size(&mut k, &mut f, id, len), Ok(()));
        assert_eq!(c.pages(id), Some(pages));
        assert_eq!(c.vmo_pages(id), Some(vmo));
        assert_eq!(k.vmos[&id].pages, vmo, "length {len}");
    }
    // a file longer than any before has a VMO as long as it needs: there is no capacity
    let big = f.create_file(ROOT, b"big").unwrap();
    f.set_size(big, 1000 * PAGE).unwrap();
    assert_eq!(c.open(&mut k, big, 1000 * PAGE), Ok(()));
    assert_eq!(k.vmos[&big].pages, 1000);
}

#[test]
fn a_truncate_under_a_child_keeps_the_vmo_and_a_later_change_shrinks_it() {
    let (mut f, id, mut data) = setup(5 * 4096 + 100);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, data.len() as u64).unwrap();
    for page in 0..6 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    k.has_child = true; // a private mapping of the file
    assert_eq!(
        c.set_size(&mut k, &mut f, id, 4096 + 100),
        Ok(()),
        "not an error"
    );
    data.truncate(4096 + 100);
    assert_eq!(k.vmos[&id].pages, 6, "the kernel kept the VMO's length");
    assert_eq!(c.vmo_pages(id), Some(6));
    assert_eq!(c.pages(id), Some(2));
    assert_eq!(
        c.held(id),
        vec![0],
        "the pages the cut touched are gone: the tail page and every one past it"
    );
    assert_eq!(
        k.vmos[&id].data.keys().copied().collect::<Vec<_>>(),
        vec![0],
        "in the kernel too"
    );
    // a touch past the file's end, inside the VMO, is a request that is failed (a mapper's PAGER fault)
    assert_eq!(read_page(&mut c, &mut k, &mut f, id, 3), None);
    assert_eq!(k.failed, vec![(id, 3, OUT_OF_RANGE)]);
    k.failed.clear();
    // the file grows again inside the VMO: no resize, and the new bytes are zeros
    assert_eq!(c.set_size(&mut k, &mut f, id, 3 * 4096), Ok(()));
    data.resize(3 * 4096, 0);
    assert_eq!(k.vmos[&id].pages, 6);
    for page in 0..3 {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page)),
            "page {page}"
        );
    }
    // the child is gone: the next change that cuts the file shrinks the VMO
    k.has_child = false;
    assert_eq!(c.set_size(&mut k, &mut f, id, 4096), Ok(()));
    assert_eq!(k.vmos[&id].pages, 1);
    assert_eq!(c.vmo_pages(id), Some(1));
}

#[test]
fn a_write_the_file_system_refuses_changes_nothing() {
    let mut f = fs(100); // a small disk
    let id = f.create_file(ROOT, b"f").unwrap();
    f.write(id, 0, &[1; 100]).unwrap();
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 100).unwrap();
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
    c.set_writable(id);
    k.store(id, 15, 0, 0xee);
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
    // a write finds it listed and drops it, kernel or no kernel
    k.drop_page(id, 0);
    assert_eq!(c.write(&mut k, &mut f, id, 0, b"new"), Ok(3));
    assert_eq!(c.held(id), Vec::<u64>::new());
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

#[test]
fn a_store_through_a_mapping_reaches_the_file_on_writeback_and_not_before() {
    let (mut f, id, mut data) = setup(10_000);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 10_000).unwrap();
    for page in 0..3 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    assert_eq!(c.writeback(&mut k, &mut f, id), Ok(0), "nothing is dirty");
    assert_eq!(k.begins, 0, "and the kernel is not asked to begin");
    // a store in page 0, and one past the end of the file in the last page (a mapper may: it is not the file's)
    k.store(id, 0, 5, 0xa5);
    k.store(id, 2, 3000, 0xc7);
    data[5] = 0xa5;
    assert_ne!(all(&mut f, id), data, "the file does not have them yet");
    assert_eq!(c.writeback(&mut k, &mut f, id), Ok(2));
    assert_eq!(
        all(&mut f, id),
        data,
        "now it does, to its length and no more"
    );
    assert_eq!(f.size(id), Ok(10_000));
    for page in 0..3 {
        assert_eq!(k.state(id, page), Some(St::Clean), "page {page}");
    }
    assert_eq!(c.stats().writebacks, 2);
    // one begin call for each run: pages 0 and 2 are two
    assert_eq!(k.begins, 2);
    assert_eq!(c.writeback(&mut k, &mut f, id), Ok(0), "and they are clean");
    // the clean pages may be dropped now
    assert_eq!(k.decommit(id, 0, 3), Ok(()));
    assert_eq!(
        read_page(&mut c, &mut k, &mut f, id, 0),
        Some(expect(&data, 0))
    );
}

#[test]
fn a_store_during_a_writeback_is_written_again() {
    let (mut f, id, mut data) = setup(3 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 3 * 4096).unwrap();
    for page in 0..3 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    k.store(id, 1, 10, 0x11);
    data[4096 + 10] = 0x11;
    // a store lands just after the pager read page 1 (the page is in transit: the mapping lost write, so this is a fault that makes it dirty again)
    k.race_after_read = Some((id, 1, 20, 0x22));
    assert_eq!(
        c.writeback(&mut k, &mut f, id),
        Ok(0),
        "done cleaned nothing: the page was stored to"
    );
    assert!(k.fired.is_some());
    assert_eq!(k.state(id, 1), Some(St::Dirty), "so it is dirty still");
    assert_eq!(
        f.read(id, 4096 + 20, 1).unwrap(),
        vec![data[4096 + 20]],
        "the second store is not on the disk"
    );
    // the second writeback writes it
    data[4096 + 20] = 0x22;
    assert_eq!(c.writeback(&mut k, &mut f, id), Ok(1));
    assert_eq!(all(&mut f, id), data);
    assert_eq!(k.state(id, 1), Some(St::Clean));
}

#[test]
fn a_dirty_page_is_never_evicted_and_a_writeback_makes_it_evictable() {
    let (mut f, id, data) = setup(10 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(3));
    c.open(&mut k, id, 10 * 4096).unwrap();
    read_page(&mut c, &mut k, &mut f, id, 0).unwrap();
    k.store(id, 0, 1, 0x99);
    for page in 1..10 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
        assert!(
            k.vmos[&id].data.contains_key(&0),
            "page 0 is the oldest and dirty: still there after page {page}"
        );
    }
    assert!(
        c.resident() <= 3,
        "the others were dropped to make room: {}",
        c.resident()
    );
    assert!(c.held(id).contains(&0));
    // the cache is not over its cap by more than the dirty pages
    assert_eq!(c.writeback(&mut k, &mut f, id), Ok(1));
    let mut want = data.clone();
    want[1] = 0x99;
    assert_eq!(all(&mut f, id), want);
    // read on: now it is the oldest clean page and goes
    for page in 1..10 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    assert!(!c.held(id).contains(&0), "page 0 was evicted once clean");
    assert!(c.resident() <= 3);
}

#[test]
fn a_protocol_write_keeps_what_a_mapping_stored_elsewhere_in_the_page() {
    let (mut f, id, mut data) = setup(2 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 2 * 4096).unwrap();
    read_page(&mut c, &mut k, &mut f, id, 0).unwrap();
    k.store(id, 0, 100, 0x77);
    data[100] = 0x77;
    // a write to the same page, elsewhere: the store is written back first, and the write does not lose it
    assert_eq!(c.write(&mut k, &mut f, id, 2000, &[9; 10]), Ok(10));
    data[2000..2010].copy_from_slice(&[9; 10]);
    assert_eq!(all(&mut f, id), data);
    assert_eq!(c.held(id), Vec::<u64>::new(), "the clean page was dropped");
    assert_eq!(
        read_page(&mut c, &mut k, &mut f, id, 0),
        Some(expect(&data, 0))
    );
    // a truncate does the same
    read_page(&mut c, &mut k, &mut f, id, 1).unwrap();
    k.store(id, 1, 50, 0x55);
    data[4096 + 50] = 0x55;
    assert_eq!(c.set_size(&mut k, &mut f, id, 4096 + 200), Ok(()));
    data.truncate(4096 + 200);
    assert_eq!(all(&mut f, id), data);
}

#[test]
fn a_store_that_lands_between_the_writeback_and_the_invalidation_is_kept_with_the_write() {
    let (mut f, id, mut data) = setup(2 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 2 * 4096).unwrap();
    read_page(&mut c, &mut k, &mut f, id, 0).unwrap();
    // the store is outside the written range: it survives, and the write is in the page too
    k.race_before_decommit = Some((id, 0, 3000, 0x31));
    assert_eq!(c.write(&mut k, &mut f, id, 10, &[8; 20]), Ok(20));
    assert!(k.fired.is_some(), "the store landed");
    data[10..30].copy_from_slice(&[8; 20]);
    data[3000] = 0x31;
    assert_eq!(
        c.held(id),
        vec![0],
        "the page the kernel keeps is still listed"
    );
    let page = k.touch(id, 0).unwrap();
    assert_eq!(page, expect(&data, 0), "it shows the write and the store");
    assert_eq!(k.state(id, 0), Some(St::Dirty));
    assert_eq!(c.writeback(&mut k, &mut f, id), Ok(1));
    assert_eq!(all(&mut f, id), data, "and the next writeback has both");
    // a store that overlaps the write: the write is the later of the two
    k.fired = None;
    k.race_before_decommit = Some((id, 0, 12, 0x44));
    assert_eq!(c.write(&mut k, &mut f, id, 10, &[7; 20]), Ok(20));
    data[10..30].copy_from_slice(&[7; 20]);
    assert_eq!(k.touch(id, 0).unwrap(), expect(&data, 0));
    assert_eq!(c.writeback(&mut k, &mut f, id), Ok(1));
    assert_eq!(all(&mut f, id), data);
}

#[test]
fn a_shrink_discards_the_stores_past_the_new_end_and_a_growth_reads_zeros_there() {
    let (mut f, id, mut data) = setup(3 * 4096);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 3 * 4096).unwrap();
    for page in 0..3 {
        read_page(&mut c, &mut k, &mut f, id, page).unwrap();
    }
    // a store in the last page (to be cut), and one past the new end in the page that holds the new end, after the writeback
    k.store(id, 2, 7, 0xee);
    k.race_before_decommit = Some((id, 1, 3000, 0xdd));
    assert_eq!(c.set_size(&mut k, &mut f, id, 4096 + 100), Ok(()));
    data.truncate(4096 + 100);
    assert_eq!(k.vmos[&id].pages, 2);
    assert!(k.fired.is_some());
    assert_eq!(all(&mut f, id), data);
    // the dirty tail page has zeros past the new end (the store there was discarded by the truncate), and the store before it survives
    let tail = k.touch(id, 1).expect("the kept page is there");
    assert!(
        tail[100..].iter().all(|&b| b == 0),
        "nothing past the end of the file"
    );
    // growing again: nothing a mapper stored there shows
    assert_eq!(c.set_size(&mut k, &mut f, id, 3 * 4096), Ok(()));
    data.resize(3 * 4096, 0);
    for page in 0..3 {
        assert_eq!(
            read_page(&mut c, &mut k, &mut f, id, page),
            Some(expect(&data, page)),
            "page {page}"
        );
    }
}

#[test]
fn a_store_past_the_end_of_the_file_does_not_show_after_the_file_grows() {
    let (mut f, id, mut data) = setup(100);
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 100).unwrap();
    read_page(&mut c, &mut k, &mut f, id, 0).unwrap();
    k.store(id, 0, 2000, 0x66); // past the end of the file, in its last page
    assert_eq!(c.set_size(&mut k, &mut f, id, 3000), Ok(()));
    data.resize(3000, 0);
    assert_eq!(all(&mut f, id), data);
    assert_eq!(
        read_page(&mut c, &mut k, &mut f, id, 0),
        Some(expect(&data, 0)),
        "the byte past the old end is zero, as the file says"
    );
}

#[test]
fn a_page_the_file_system_will_not_take_stays_dirty_and_the_rest_are_written() {
    // a disk too small for a file that was made sparse and then stored into
    let mut f = fs(100);
    let id = f.create_file(ROOT, b"f").unwrap();
    f.set_size(id, 150 * PAGE).unwrap();
    let mut k = Kernel::default();
    let mut c = Cache::new(Some(100));
    c.open(&mut k, id, 150 * PAGE).unwrap();
    for page in 0..150 {
        read_page(&mut c, &mut k, &mut f, id, page)
            .unwrap_or_else(|| panic!("page {page}: {:?}", k.failed));
        k.store(id, page, 0, page as u8 + 1);
    }
    let r = c.writeback(&mut k, &mut f, id);
    assert!(matches!(r, Err(OpError::Fs(_))), "{r:?}");
    let left = k.dirty_pages(id);
    assert!(
        !left.is_empty() && left.len() < 150,
        "some were written, the rest stay dirty: {left:?}"
    );
    for p in &left {
        assert_eq!(k.state(id, *p), Some(St::Dirty), "page {p} is dirty again");
    }
    for page in 0..150u64 {
        if !left.contains(&page) {
            assert_eq!(f.read(id, page * PAGE, 1).unwrap(), vec![page as u8 + 1]);
        }
    }
    // the dirty pages were not dropped
    assert_eq!(k.decommit(id, 0, 150), Err(PagerError(KEPT)));
    for p in &left {
        assert!(k.vmos[&id].data.contains_key(p));
    }
}

#[test]
fn a_patch_has_zeros_around_the_data() {
    let p = Patch {
        offset: 5,
        data: &[1, 2, 3],
    };
    assert_eq!(p.bytes(3, 10), vec![0, 0, 1, 2, 3, 0, 0]);
    assert_eq!(p.bytes(6, 7), vec![2]);
    assert_eq!(Patch::ZEROS.bytes(0, 4), vec![0; 4]);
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

/// Every page the kernel holds is listed by the table, and is what a mapping shows (`view`: the file's bytes with the stores made through mappings);
/// a page that is not dirty is what the file holds now (nothing the disk lacks is hidden in a clean page); the table is within the cap but for
/// the dirty pages; the VMO is the file's size; nothing was supplied that was already there; after a writeback the file is the view.
fn check(
    c: &Cache,
    k: &Kernel,
    f: &mut Fs<MemDevice>,
    view: &BTreeMap<NodeId, Vec<u8>>,
    ctx: &str,
) {
    let mut resident = 0;
    let mut dirty = 0;
    for (&node, v) in &k.vmos {
        let listed = c.held(node);
        let disk = all(f, node);
        let len = view[&node].len() as u64;
        for (&p, d) in &v.data {
            assert!(
                listed.contains(&p),
                "{ctx}: node {node} page {p} is in the kernel and not in the table"
            );
            assert_eq!(
                d,
                &expect(&view[&node], p),
                "{ctx}: node {node} page {p} is not what a mapping shows"
            );
            if v.state[&p] == St::Clean {
                assert_eq!(
                    d,
                    &expect(&disk, p),
                    "{ctx}: node {node} page {p} is clean and not what the file holds"
                );
            } else {
                dirty += 1;
            }
            assert_ne!(
                v.state[&p],
                St::Transit,
                "{ctx}: a page left in transit by a call that returned"
            );
        }
        assert!(
            v.pages >= pages_for(len).max(1),
            "{ctx}: the VMO is shorter than the file"
        );
        assert_eq!(
            c.vmo_pages(node),
            Some(v.pages),
            "{ctx}: the table knows the VMO's size"
        );
        if !k.ever_child {
            assert_eq!(
                v.pages,
                pages_for(len).max(1),
                "{ctx}: with no child the VMO is the file's size"
            );
        }
        assert_eq!(
            c.pages(node),
            Some(pages_for(len)),
            "{ctx}: the table's pages are the file's"
        );
        assert!(
            v.data
                .keys()
                .all(|&p| p < pages_for(len) || v.state[&p] != St::Clean),
            "{ctx}: a clean page past the end of the file is in the kernel"
        );
        // a page the kernel does not hold, or holds clean, is the view's on the disk too
        for p in 0..pages_for(len) {
            if v.state.get(&p).copied().unwrap_or(St::Clean) == St::Clean {
                assert_eq!(
                    expect(&disk, p),
                    expect(&view[&node], p),
                    "{ctx}: node {node} page {p} is clean and the file lacks what the mapping shows"
                );
            }
        }
        resident += listed.len();
    }
    for (&node, r) in view {
        if !k.vmos.contains_key(&node) {
            assert_eq!(&all(f, node), r, "{ctx}: a file with no VMO is the view");
        }
    }
    assert_eq!(c.resident(), resident, "{ctx}: the count is the table's");
    assert!(
        c.resident() <= c.cap().unwrap() + dirty,
        "{ctx}: over the cap by more than the dirty pages"
    );
    assert_eq!(
        k.wasted, 0,
        "{ctx}: a page was supplied that was already there"
    );
}

#[test]
fn random_operations_keep_every_page_clean_or_dirty_and_nothing_lost() {
    for seed in 1..=24u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut f = fs(4000);
        let mut k = Kernel::default();
        let cap = 3 + rng.below(8) as usize;
        let mut c = Cache::new(Some(cap));
        let mut view: BTreeMap<NodeId, Vec<u8>> = BTreeMap::new();
        let mut nodes = Vec::new();
        for i in 0..3u8 {
            let id = f.create_file(ROOT, &[b'a' + i]).unwrap();
            let d = pattern(rng.below(20_000) as usize, i);
            f.write(id, 0, &d).unwrap();
            view.insert(id, d);
            nodes.push(id);
        }
        for step in 0..300 {
            let node = nodes[rng.below(3) as usize];
            let len = view[&node].len() as u64;
            let ctx = format!("seed {seed} step {step}");
            match rng.below(15) {
                0 | 1 => {
                    // a write, in or past the file, sometimes with a store landing before the invalidation
                    let off = rng.below(len + 6000);
                    let n = 1 + rng.below(9000) as usize;
                    let d = pattern(n, step as u8);
                    let race = if c.has(node) && len > 0 && rng.below(3) == 0 {
                        let pos = rng.below(len);
                        let r = (
                            node,
                            pos / PAGE,
                            (pos % PAGE) as usize,
                            0xd0 + (step as u8 & 15),
                        );
                        k.race_before_decommit = Some(r);
                        k.fired = None;
                        Some(r)
                    } else {
                        None
                    };
                    assert_eq!(c.write(&mut k, &mut f, node, off, &d), Ok(n), "{ctx}");
                    let r = view.get_mut(&node).unwrap();
                    if let (Some(_), Some((_, p, o, b))) = (race, k.fired.take()) {
                        // the store came first, then the write overwrote what it overlaps
                        r[(p * PAGE) as usize + o] = b;
                    }
                    k.race_before_decommit = None;
                    if r.len() < off as usize + n {
                        r.resize(off as usize + n, 0);
                    }
                    r[off as usize..off as usize + n].copy_from_slice(&d);
                }
                2 => {
                    let size = rng.below(30_000);
                    let race = if c.has(node) && len > 0 && rng.below(3) == 0 {
                        let pos = rng.below(len);
                        k.race_before_decommit =
                            Some((node, pos / PAGE, (pos % PAGE) as usize, 0xe0));
                        k.fired = None;
                        true
                    } else {
                        false
                    };
                    assert_eq!(c.set_size(&mut k, &mut f, node, size), Ok(()), "{ctx}");
                    let r = view.get_mut(&node).unwrap();
                    if let (true, Some((_, p, o, b))) = (race, k.fired.take()) {
                        r[(p * PAGE) as usize + o] = b;
                    }
                    k.race_before_decommit = None;
                    r.resize(size as usize, 0);
                }
                3..=5 => {
                    if c.has(node) {
                        // (a page or two past the end too: a fault)
                        let have = pages_for(view[&node].len() as u64);
                        let page = rng.below(have + 2);
                        k.failed.clear();
                        let got = read_page(&mut c, &mut k, &mut f, node, page);
                        if page < have {
                            assert_eq!(got, Some(expect(&view[&node], page)), "{ctx}: page {page}");
                        } else {
                            assert_eq!(got, None, "{ctx}: page {page} is past the end");
                            assert_eq!(k.failed, vec![(node, page, OUT_OF_RANGE)], "{ctx}");
                        }
                    }
                }
                6 | 7 => {
                    // a store through a mapping, to a page that is there, inside the file
                    if let Some(v) = k.vmos.get(&node) {
                        let there: Vec<u64> = v.data.keys().copied().collect();
                        if !there.is_empty() && len > 0 {
                            let p = there[rng.below(there.len() as u64) as usize];
                            let hi = (len - p * PAGE).min(PAGE);
                            let off = rng.below(hi);
                            let b = 1 + rng.below(255) as u8;
                            k.store(node, p, off as usize, b);
                            view.get_mut(&node).unwrap()[(p * PAGE + off) as usize] = b;
                        }
                    }
                }
                8 => {
                    // the kernel reclaims a clean page of its own accord
                    if let Some(v) = k.vmos.get(&node) {
                        if !v.data.is_empty() {
                            let p = *v
                                .data
                                .keys()
                                .nth(rng.below(v.data.len() as u64) as usize)
                                .unwrap();
                            k.drop_page(node, p);
                        }
                    }
                }
                9 | 10 => {
                    // a writeback, with a store landing after the pager read a page (in transit, so dirty again)
                    let mut raced = false;
                    if let Some(&p) = k.dirty_pages(node).first() {
                        if rng.below(2) == 0 {
                            let hi = (len.saturating_sub(p * PAGE)).min(PAGE);
                            if hi > 0 {
                                let off = rng.below(hi);
                                k.race_after_read = Some((node, p, off as usize, 0xf1));
                                k.fired = None;
                                raced = true;
                            }
                        }
                    }
                    let r = c.writeback(&mut k, &mut f, node);
                    assert!(r.is_ok(), "{ctx}: {r:?}");
                    k.race_after_read = None;
                    if raced {
                        if let Some((_, p, o, b)) = k.fired.take() {
                            view.get_mut(&node).unwrap()[(p * PAGE) as usize + o] = b;
                        }
                    }
                }
                11 => {
                    let r = hear_and_writeback_all(&mut c, &mut k, &mut f);
                    assert!(r.is_ok(), "{ctx}: {r:?}");
                    // (no race here: after it, every page is clean or was never dirty)
                    for (&n, v) in &view {
                        if k.vmos.contains_key(&n) {
                            assert!(k.dirty_pages(n).is_empty(), "{ctx}");
                            assert_eq!(&all(&mut f, n), v, "{ctx}: the file is the view");
                        }
                    }
                }
                13 => {
                    // a private mapping of a file comes and goes (the kernel will not shrink a VMO that has a child)
                    k.has_child = !k.has_child;
                    k.ever_child |= k.has_child;
                }
                12 if !c.has(node) => {
                    c.open(&mut k, node, len).unwrap();
                    c.set_writable(node);
                }
                _ => {}
            }
            check(&c, &k, &mut f, &view, &ctx);
        }
        // at the end a writeback makes the file the view, and the file system is whole
        hear_and_writeback_all(&mut c, &mut k, &mut f).unwrap();
        for (&node, r) in &view {
            assert_eq!(&all(&mut f, node), r, "seed {seed}");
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
    let mut c = Cache::new(Some(8));
    c.open(&mut k, id, 4096).unwrap();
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

/// SIO4: a file nobody holds any more is let go: its pages are dropped, its VMO is cut to a page, its place in the file limit is free.
#[test]
fn closing_a_file_drops_its_pages_and_frees_its_place() {
    let (mut fs, id, _) = setup(3 * PAGE as usize);
    let (mut k, mut c) = (Kernel::default(), Cache::new(Some(64)));
    c.open(&mut k, id, 3 * PAGE).unwrap();
    for page in 0..3 {
        assert_eq!(c.serve(&mut k, &mut fs, id, page), Served::Done);
    }
    c.set_writable(id);
    assert_eq!(c.resident(), 3);
    assert!(c.close(&mut k, id));
    assert_eq!((c.resident(), c.files()), (0, 0));
    assert!(!c.has(id) && !c.is_writable(id));
    assert_eq!(k.vmos[&id].pages, 1);
    assert!(
        k.vmos[&id].data.is_empty(),
        "somebody who kept a handle keeps nothing"
    );
    assert_eq!(c.open(&mut k, id, 3 * PAGE), Ok(()), "the place is free");
    c.close(&mut k, id);
    c.close(&mut k, id);
}

/// SIO4: a child of the VMO keeps it: a private mapping's faults ask this pager, so nothing goes while the child lives, a VMO of one page included.
#[test]
fn closing_a_file_with_a_child_keeps_it() {
    for pages in [1, 3] {
        let (mut fs, id, _) = setup((pages * PAGE) as usize);
        let (mut k, mut c) = (Kernel::default(), Cache::new(Some(64)));
        c.open(&mut k, id, pages * PAGE).unwrap();
        for page in 0..pages {
            assert_eq!(c.serve(&mut k, &mut fs, id, page), Served::Done);
        }
        k.has_child = true;
        assert!(!c.close(&mut k, id), "{pages} pages");
        assert!(c.has(id));
        assert_eq!(c.resident(), pages as usize);
        assert_eq!(k.vmos[&id].data.len(), pages as usize);
        k.has_child = false;
        assert!(c.close(&mut k, id));
        assert_eq!((c.resident(), c.files()), (0, 0));
    }
}

/// SIO4: a page stored to since the writeback keeps the VMO, at its length; an unlinked file's dirty pages may be given up.
#[test]
fn closing_a_file_keeps_a_dirty_page_until_it_is_given_up() {
    let (mut fs, id, _) = setup(3 * PAGE as usize);
    let (mut k, mut c) = (Kernel::default(), Cache::new(Some(64)));
    c.open(&mut k, id, 3 * PAGE).unwrap();
    c.set_writable(id);
    assert_eq!(c.serve(&mut k, &mut fs, id, 0), Served::Done);
    for page in [0, 1] {
        assert_eq!(c.serve(&mut k, &mut fs, id, page), Served::Done);
        k.store(id, page, 1, 0x5a);
        assert!(!c.close(&mut k, id), "page {page}");
        assert!(c.has(id));
        assert_eq!(k.vmos[&id].pages, 3);
        assert_eq!(k.vmos[&id].data[&page][1], 0x5a, "nothing was dropped");
        c.discard(&mut k, id);
        assert!(c.close(&mut k, id));
        assert!(k.vmos[&id].data.is_empty());
        assert_eq!(c.open(&mut k, id, 3 * PAGE), Ok(()));
    }
}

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
fn a_refused_supply_with_dirty_pages_only_fails_the_request_and_drops_no_dirty_page() {
    let mut f = fs(400);
    let mut k = Kernel::default();
    let mut c = Cache::new(None);
    let (a, b) = (sparse(&mut f, "a", 8), sparse(&mut f, "b", 8));
    c.open(&mut k, a, 8 * PAGE).unwrap();
    c.open(&mut k, b, 8 * PAGE).unwrap();
    fill(&mut c, &mut k, &mut f, a, 8);
    c.set_writable(a);
    for p in 0..8 {
        k.store(a, p, 0, 1);
    }
    k.refuse_supplies = vec![QUOTA];
    assert_eq!(c.serve(&mut k, &mut f, b, 0), Served::Done);
    assert_eq!(k.failed, vec![(b, 0, QUOTA)], "the request fails");
    assert_eq!(c.resident(), 8);
    assert_eq!(k.dirty_pages(a).len(), 8, "no dirty page was dropped");
    // the commit interval cleans them, and the next request is served by the retry
    hear_and_writeback_all(&mut c, &mut k, &mut f).unwrap();
    k.failed.clear();
    k.refuse_supplies = vec![QUOTA];
    assert_eq!(c.serve(&mut k, &mut f, b, 0), Served::Done);
    assert!(k.failed.is_empty() && k.vmos[&b].data.contains_key(&0));
}

/// The visit count at two sizes: a refused supply makes at most `n + RETRY_TRIM` decommits however many dirty pages the cache holds, and the clean
/// page of a read-only file is the one dropped, so the request is served.
#[test]
fn a_refused_supply_tries_a_bounded_number_of_pages_at_any_size() {
    let mut counts = Vec::new();
    for dirty in [1_000u64, 10_000] {
        let mut f = fs(dirty * 2 + 400);
        let mut k = Kernel::default();
        let mut c = Cache::new(None);
        let (w, ro, other) = (
            sparse(&mut f, "w", dirty),
            sparse(&mut f, "ro", 4),
            sparse(&mut f, "other", 4),
        );
        for (id, pages) in [(w, dirty), (ro, 4), (other, 4)] {
            c.open(&mut k, id, pages * PAGE).unwrap();
        }
        c.set_writable(other); // (its clean pages are on the list with the dirty ones)
        fill(&mut c, &mut k, &mut f, w, dirty);
        c.set_writable(w);
        for p in 0..dirty {
            k.store(w, p, 0, 1);
        }
        // the read-only file's page is the newest of them all
        fill(&mut c, &mut k, &mut f, ro, 1);
        k.refuse_supplies = vec![QUOTA];
        let before = k.decommits;
        assert_eq!(c.serve(&mut k, &mut f, other, 0), Served::Done);
        let made = k.decommits - before;
        assert!(k.failed.is_empty(), "served at {dirty} dirty pages");
        assert!(
            !k.vmos[&ro].data.contains_key(&0),
            "the read-only file's page went"
        );
        assert!(
            // (n + RETRY_TRIM: the trim's tries and the give-backs together)
            made <= 1 + doofs::cache::RETRY_TRIM as u64,
            "{made} decommits at {dirty}"
        );
        // with the read-only page gone, only dirty pages are left: the request fails at once, after at most n + 64 tries
        k.refuse_supplies = vec![QUOTA];
        let before = k.decommits;
        assert_eq!(c.serve(&mut k, &mut f, other, 1), Served::Done);
        let made = k.decommits - before;
        assert_eq!(k.failed.len(), 1, "the page fails at {dirty} dirty pages");
        assert!(
            // (n + RETRY_TRIM: the trim's tries and the give-backs together)
            made <= 1 + doofs::cache::RETRY_TRIM as u64,
            "{made} decommits at {dirty}"
        );
        counts.push(made);
    }
    assert_eq!(
        counts[0], counts[1],
        "the same work at both sizes: {counts:?}"
    );
}

#[test]
fn a_file_given_out_with_write_moves_its_pages_to_the_list_that_may_be_dirty() {
    let mut f = fs(100);
    let mut k = Kernel::default();
    let mut c = Cache::new(None);
    let (a, b) = (sparse(&mut f, "a", 4), sparse(&mut f, "b", 4));
    c.open(&mut k, a, 4 * PAGE).unwrap();
    c.open(&mut k, b, 4 * PAGE).unwrap();
    fill(&mut c, &mut k, &mut f, a, 4);
    fill(&mut c, &mut k, &mut f, b, 4);
    c.set_writable(a); // (its handle may store from now on)
    c.set_writable(a); // (and again: once)
    k.store(a, 0, 0, 1);
    // memd's trim: the read-only file's pages first, whatever their age, then the rest; the dirty page stays
    assert_eq!(c.trim_to(&mut k, 2), 6, "two are left");
    assert_eq!(c.held(b), Vec::<u64>::new());
    // (the dirty page 0 is tried first, is kept, and goes to the newest end; the clean 1 and 2 go)
    assert_eq!(c.held(a), vec![0, 3]);
    assert_eq!(k.dirty_pages(a), vec![0]);
}

#[test]
fn writeback_all_looks_only_at_the_files_that_may_be_dirty() {
    let mut counts = Vec::new();
    for files in [110u32, 1_100] {
        let mut f = fs(200);
        let mut k = Kernel::default();
        let mut c = Cache::new(None);
        let real = f.create_file(ROOT, b"real").unwrap();
        f.write(real, 0, &pattern(2 * PAGE as usize, 1)).unwrap();
        c.open(&mut k, real, 2 * PAGE).unwrap();
        c.set_writable(real);
        // many more files whose VMOs may be written and have never been
        for i in 0..files as u64 {
            let node = 100_000 + i;
            c.open(&mut k, node, PAGE).unwrap();
            c.set_writable(node);
        }
        // nothing is noted: nothing is looked at
        let before = k.dirty_queries;
        c.writeback_all(&mut k, &mut f).unwrap();
        assert_eq!(k.dirty_queries - before, 0, "no file may be dirty");
        // a notice for one
        fill(&mut c, &mut k, &mut f, real, 2);
        k.store(real, 1, 3, 0xaa);
        let before = k.dirty_queries;
        assert_eq!(hear_and_writeback_all(&mut c, &mut k, &mut f), Ok(1));
        let one = k.dirty_queries - before;
        assert_eq!(one, 1, "one look at {files} files");
        assert_eq!(all(&mut f, real)[PAGE as usize + 3], 0xaa);
        // (it found dirty pages, so it stays; the next look finds none and takes it out)
        let before = k.dirty_queries;
        c.writeback_all(&mut k, &mut f).unwrap();
        assert_eq!(k.dirty_queries - before, 1);
        let before = k.dirty_queries;
        c.writeback_all(&mut k, &mut f).unwrap();
        assert_eq!(
            k.dirty_queries - before,
            0,
            "it left the set once it was clean"
        );
        // a lost notice: the sweep looks at every file once
        k.store(real, 0, 0, 0xbb);
        k.notices.clear(); // (lost)
        c.sweep_all();
        let before = k.dirty_queries;
        assert_eq!(c.writeback_all(&mut k, &mut f), Ok(1), "the sweep found it");
        assert_eq!(
            k.dirty_queries - before,
            files as u64 + 1,
            "every writable file, once"
        );
        // and not again
        k.store(real, 0, 0, 0xcc);
        c.note_dirty(real);
        let before = k.dirty_queries;
        c.writeback_all(&mut k, &mut f).unwrap();
        assert_eq!(k.dirty_queries - before, 1, "back to the one");
        counts.push(one);
    }
    assert_eq!(counts[0], counts[1]);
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
