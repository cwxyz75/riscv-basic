//! `fsd`'s page cache (T316; OS-ARCHITECTURE sections 6.3 and 12, the FS-SPEC amendment of 2026-12-01, OD212, OD234): one pager VMO per file
//! that has been given out (`GetVmo`), whose pages `fsd` supplies from the file's blocks when a reader (a mapping in a client, or a kernel copy
//! into one) touches a page nobody has supplied. This module is the pure half: what is resident, what a request, a write, a truncate and the cap
//! do to it, behind two narrow traits (the kernel's pager calls, and the file's bytes) so that a host model can stand in for both.
//!
//! **The rules it keeps** (each is a test in `doofs/tests/cache.rs`):
//!
//! * **The cache is always clean.** A page in it is a copy of what the file's blocks hold now. A protocol write goes to the file system first
//!   (`Fs::write`: the same blocks, the same quota, `NO_SPACE` at the call, the same commit as before: the power-cut harness and `fsck.doofs`
//!   do not know the cache exists) and then **invalidates** the pages it touched (`vmo_decommit`: the next touch is a request again, served from
//!   the new blocks). So a page is never newer than the disk and eviction can always drop one. Stores through a shared writable mapping would make
//!   pages newer than the disk; they need the kernel's dirty tracking (T317), and until then a disk file's handle has no WRITE.
//! * **`fsd` never touches a page of its own VMOs.** A thread that touches an unsupplied page of a VMO it is the pager of waits for itself. `fsd`
//!   is one thread, and the kernel may drop a clean page of a pager's VMO at any time (OD236), so it cannot know a page is there: it reads a file's
//!   bytes from the file system (`Source`) and never through its VMO. What it does to a VMO is supply (a page moved in from an anonymous VMO),
//!   decommit and fail, none of which touches a page.
//! * **A page is supplied when it is asked for, once per request** (the kernel asks once however many threads wait), zero padded past the end
//!   of the file. A request for a page this table thinks is resident means the kernel dropped it: it is supplied again.
//! * **The VMO is as big as the file can ever be, and the file's length says which pages are there.** A pager's VMO cannot be resized (the
//!   kernel's `vmo_set_size` needs a RESIZABLE VMO and `pager_create_vmo` has no way to ask for one: the question is `Q-PXM-PAGERSIZE`), so a
//!   file's VMO is made at its capacity (the volume's largest file, no page of it charged until supplied) and a request for a page wholly past
//!   the end of the file is failed (a mapper's PAGER fault, as Linux's SIGBUS past the end of a truncated file); a page that holds the end of
//!   the file is zero past it. A shrink drops the pages it cuts and the page that held the old tail (decommit: a later touch is a request); a
//!   growth needs nothing (the tail of the last page was zero, and a page the file has just gained is supplied when asked for).
//! * **The cache is within its cap** in pages after every request: the oldest supplied pages are decommitted (a later touch is a request).
//!   The cap and the number of files are `fsd`'s own limits, since the pages are charged to `fsd`'s job (OD212: the creator pays, as NT's
//!   system cache belongs to no client).
//! * **What is resident is a subset of what this table says**: whatever the kernel holds, the table lists, so an invalidation reaches every
//!   page that could be stale.

use crate::{Fs, FsError, NodeId};
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use fsfmt::Device;

/// A page, as the kernel counts them.
pub const PAGE: u64 = 4096;

/// The status a request for a page past the end of the file is failed with (the kernel's `INVALID_ARGS`).
pub const OUT_OF_RANGE: i32 = -4;

/// A refused kernel call: the kernel's status code, which `fsd` passes on as the reply's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagerError(pub i32);

/// The kernel half, as `fsd` uses it: the calls on one file's pager VMO. Nothing here touches a page of a VMO.
pub trait Pages {
    /// Make the VMO of `node`, `pages` pages, none supplied (`pager_create_vmo`, the key the node id).
    fn create(&mut self, node: NodeId, pages: u64) -> Result<(), PagerError>;
    /// Move `data` (exactly one page) in as page `page` (`pager_supply`).
    fn supply(&mut self, node: NodeId, page: u64, data: &[u8]) -> Result<(), PagerError>;
    /// The pager cannot supply `page`: its waiters fail with `status` (`pager_fail`).
    fn fail(&mut self, node: NodeId, page: u64, status: i32);
    /// Drop `count` pages from `page` on: the next touch asks again (`vmo_decommit`).
    fn decommit(&mut self, node: NodeId, page: u64, count: u64) -> Result<(), PagerError>;
}

/// The file's bytes, from the file system (`Fs::read`): up to `len` at `offset`, fewer at the end of the file. The error is the status to fail a
/// request with.
pub trait Source {
    fn read(&mut self, node: NodeId, offset: u64, len: usize) -> Result<Vec<u8>, i32>;
}

impl<D: Device> Source for Fs<D> {
    fn read(&mut self, node: NodeId, offset: u64, len: usize) -> Result<Vec<u8>, i32> {
        Fs::read(self, node, offset, len).map_err(|_| proto::file::status::IO_ERROR)
    }
}

/// Why a write or a truncate through the cache failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpError {
    /// The file system refused: the file and the cache are as they were.
    Fs(FsError),
    /// The file changed and the kernel refused to drop a page that shows the old bytes (the page stays listed, so the next change to it drops it).
    Pager(PagerError),
}

/// What the cache has done, for tests and for a server that wants to say.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Requests served (or failed).
    pub requests: u64,
    /// Pages supplied.
    pub supplies: u64,
    /// Pages decommitted to stay within the cap.
    pub evictions: u64,
    /// Pages decommitted because a write or a truncate changed them.
    pub invalidations: u64,
}

struct Entry {
    /// The pages the file has now: its length rounded up. A request for a page at or past this fails.
    pages: u64,
    /// The pages supplied (or possibly supplied), each with the stamp of its supply.
    held: BTreeMap<u64, u64>,
}

/// The pages a file of `len` bytes has: its length rounded up (an empty file has none).
pub fn pages_for(len: u64) -> u64 {
    len.div_ceil(PAGE)
}

pub struct Cache {
    cap: usize,
    max_files: usize,
    /// The size of every file's VMO, in pages: the largest a file can be.
    capacity: u64,
    tick: u64,
    resident: usize,
    files: BTreeMap<NodeId, Entry>,
    /// Stamp to (file, page): the oldest first.
    lru: BTreeMap<u64, (NodeId, u64)>,
    stats: Stats,
}

impl Cache {
    /// A cache of at most `cap` resident pages over at most `max_files` files, each file's VMO `capacity` pages (at least one).
    pub fn new(cap: usize, max_files: usize, capacity: u64) -> Cache {
        Cache {
            cap,
            max_files,
            capacity: capacity.max(1),
            tick: 0,
            resident: 0,
            files: BTreeMap::new(),
            lru: BTreeMap::new(),
            stats: Stats::default(),
        }
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Pages the table says are resident.
    pub fn resident(&self) -> usize {
        self.resident
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn files(&self) -> usize {
        self.files.len()
    }

    /// Does `node` have a VMO?
    pub fn has(&self, node: NodeId) -> bool {
        self.files.contains_key(&node)
    }

    /// The pages `node`'s file has, as the cache knows (None without a VMO).
    pub fn pages(&self, node: NodeId) -> Option<u64> {
        self.files.get(&node).map(|e| e.pages)
    }

    /// The pages of `node` the table says are resident, in order.
    pub fn held(&self, node: NodeId) -> Vec<u64> {
        self.files
            .get(&node)
            .map(|e| e.held.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Make `node`'s VMO if it has none, for a file of `len` bytes. `Err` with nothing made when the file is longer than a VMO can be
    /// (`too_big`), the cache already holds its most files (`quota`), or the kernel refuses.
    pub fn open<P: Pages>(
        &mut self,
        p: &mut P,
        node: NodeId,
        len: u64,
        (quota, too_big): (i32, i32),
    ) -> Result<(), PagerError> {
        if self.files.contains_key(&node) {
            return Ok(());
        }
        if pages_for(len) > self.capacity {
            return Err(PagerError(too_big));
        }
        if self.files.len() >= self.max_files {
            return Err(PagerError(quota));
        }
        p.create(node, self.capacity)?;
        self.files.insert(
            node,
            Entry {
                pages: pages_for(len),
                held: BTreeMap::new(),
            },
        );
        Ok(())
    }

    /// After the file system changed the bytes `[from, to)` of `node` (a write, or the length cut from `to` down to `from`) and left the file
    /// `new_len` long: drop the pages the range touches, so the next touch asks and is served the new bytes, and note how many pages the file has.
    /// Nothing for a file with no VMO.
    pub fn changed<P: Pages>(
        &mut self,
        p: &mut P,
        node: NodeId,
        (from, to): (u64, u64),
        new_len: u64,
    ) -> Result<(), PagerError> {
        let Some(e) = self.files.get_mut(&node) else {
            return Ok(());
        };
        e.pages = pages_for(new_len);
        debug_assert!(to > from, "a range of bytes that changed");
        let first = from / PAGE;
        let last = to.div_ceil(PAGE); // (exclusive)
        let hit: Vec<u64> = e.held.range(first..last).map(|(&pg, _)| pg).collect();
        let mut result = Ok(());
        let mut at = 0;
        while at < hit.len() {
            // one call for a run of neighbours
            let mut end = at + 1;
            while end < hit.len() && hit[end] == hit[end - 1] + 1 {
                end += 1;
            }
            let (pg, count) = (hit[at], (end - at) as u64);
            match p.decommit(node, pg, count) {
                Ok(()) => {
                    for &q in &hit[at..end] {
                        if let Some(stamp) = e.held.remove(&q) {
                            self.lru.remove(&stamp);
                            self.resident -= 1;
                            self.stats.invalidations += 1;
                        }
                    }
                }
                Err(err) => result = Err(err),
            }
            at = end;
        }
        result
    }

    /// A request for `page` of `node` arrived: read the file's page and supply it, then keep the cache within its cap. A page past the end of the
    /// file, or one the file cannot read, fails its waiters.
    pub fn serve<P: Pages, S: Source>(&mut self, p: &mut P, src: &mut S, node: NodeId, page: u64) {
        self.stats.requests += 1;
        let Some(e) = self.files.get_mut(&node) else {
            return;
        };
        if page >= e.pages {
            p.fail(node, page, OUT_OF_RANGE);
            return;
        }
        let mut buf = vec![0u8; PAGE as usize];
        match src.read(node, page * PAGE, PAGE as usize) {
            Ok(d) => {
                let n = d.len().min(buf.len());
                buf[..n].copy_from_slice(&d[..n]);
            }
            Err(status) => {
                p.fail(node, page, status);
                return;
            }
        }
        match p.supply(node, page, &buf) {
            Ok(()) => {
                self.stats.supplies += 1;
                self.tick += 1;
                let stamp = self.tick;
                if let Some(old) = e.held.insert(page, stamp) {
                    // (the kernel had dropped it)
                    self.lru.remove(&old);
                } else {
                    self.resident += 1;
                }
                self.lru.insert(stamp, (node, page));
                self.trim(p);
            }
            Err(err) => {
                // (a page that did move stays moved: make sure none is left that the table does not list)
                let _ = p.decommit(node, page, 1);
                p.fail(node, page, err.0);
            }
        }
    }

    /// Decommit the oldest pages until the cache is within its cap. Only clean pages are ever dropped (the cache has no other kind: T317 will
    /// keep a page the disk does not have until it is written back).
    pub fn trim<P: Pages>(&mut self, p: &mut P) {
        while self.resident > self.cap {
            let Some((&stamp, &(node, page))) = self.lru.iter().next() else {
                break;
            };
            if p.decommit(node, page, 1).is_err() {
                // (it stays in the table: dropping it would let a stale page hide from the next invalidation)
                break;
            }
            self.lru.remove(&stamp);
            if let Some(e) = self.files.get_mut(&node) {
                e.held.remove(&page);
            }
            self.resident -= 1;
            self.stats.evictions += 1;
        }
    }

    /// `Fs::write` through the cache: the file system writes (blocks, quota and `NO_SPACE` as before), then the pages the write touched are
    /// invalidated. A file with no VMO costs the file system's write and nothing else.
    pub fn write<D: Device, P: Pages>(
        &mut self,
        p: &mut P,
        fs: &mut Fs<D>,
        node: NodeId,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, OpError> {
        let n = fs.write(node, offset, data).map_err(OpError::Fs)?;
        if n > 0 && self.has(node) {
            let len = fs.size(node).map_err(OpError::Fs)?;
            self.changed(p, node, (offset, offset + n as u64), len)
                .map_err(OpError::Pager)?;
        }
        Ok(n)
    }

    /// `Fs::set_size` through the cache: the file system's, then a shrink drops the pages that held the old tail.
    pub fn set_size<D: Device, P: Pages>(
        &mut self,
        p: &mut P,
        fs: &mut Fs<D>,
        node: NodeId,
        size: u64,
    ) -> Result<(), OpError> {
        let old = fs.size(node).map_err(OpError::Fs)?;
        fs.set_size(node, size).map_err(OpError::Fs)?;
        if self.has(node) {
            if size < old {
                self.changed(p, node, (size, old), size)
                    .map_err(OpError::Pager)?;
            } else if let Some(e) = self.files.get_mut(&node) {
                e.pages = pages_for(size);
            }
        }
        Ok(())
    }
}
