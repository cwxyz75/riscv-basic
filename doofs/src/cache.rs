//! `fsd`'s page cache (T316; OS-ARCHITECTURE sections 6.3 and 12, the FS-SPEC amendment of 2026-12-01, OD212, OD234): one pager VMO per file
//! that has been given out (`GetVmo`), whose pages `fsd` supplies from the file's blocks when a reader (a mapping in a client, or a kernel copy
//! into one) touches a page nobody has supplied. This module is the pure half: what is resident, what a request, a write, a truncate and the cap
//! do to it, behind two narrow traits (the kernel's pager calls, and the file's bytes) so that a host model can stand in for both.
//!
//! **The rules it keeps** (each is a test in `doofs/tests/cache.rs`):
//!
//! * **A page the disk lacks is never dropped.** A page is *clean* (a copy
//!   of what the file's blocks hold) or *dirty* (a store through a shared writable mapping, or a `vmo_write`, made it newer than the disk: T317;
//!   the kernel keeps it and says so, PG2). `fsd` writes the dirty pages back (`writeback`: begin, read each page, `Fs::write`, done) on its
//!   commit interval, on `Sync` and `fsync`, before a read of the file (so `read` sees what a mapping stored), before a protocol write or a
//!   truncate, and at the end; a page stored to meanwhile is dirty again and is written again. A protocol write goes to the file system first
//!   (`Fs::write`: the same blocks, the same quota, `NO_SPACE` at the call, the same commit as before: the power-cut harness and `fsck.doofs`
//!   do not know the cache exists) and then **invalidates** the pages it touched (`vmo_decommit`: the next touch is a request again, served from
//!   the new blocks). A page that went dirty between the writeback and the invalidation (the kernel keeps it and answers BAD_STATE) is not
//!   dropped: the new bytes are stored into it, so it shows the write and the store both.
//! * **`fsd` never touches a page of its own VMOs that may be absent.** A thread that touches an unsupplied page of a VMO it is the pager of waits
//!   for itself. `fsd` is one thread, and the kernel may drop a clean page of a pager's VMO at any time (OD236), so it cannot know a clean page
//!   is there: it reads a file's bytes from the file system (`Source`) and never through its VMO. What it does to a VMO is supply (a page moved
//!   in from an anonymous VMO), decommit, fail and resize, none of which touches a page; the one exception is a dirty page, which the kernel
//!   never drops (`read_page` for the writeback, `write_bytes` to keep a page that went dirty during an invalidation).
//! * **A page is supplied when it is asked for, once per request** (the kernel asks once however many threads wait), zero padded past the end
//!   of the file. A request for a page this table thinks is resident means the kernel dropped it: it is supplied again. Neighbours go in **runs**
//!   of one supply (SIO3): all the pages a request names, and, for a file read in order, up to [`Cache::with_read_ahead`]'s pages that are not
//!   yet resident.
//! * **A request whose bytes are still on their way is not answered** (SIO3, [`Served::Pending`]): nothing is supplied or failed, and the caller
//!   asks again.
//! * **The VMO follows the file's length** (OD248: a pager's VMO may be RESIZABLE): it is the file's pages rounded up, at least one (a VMO cannot
//!   be empty), grown by a write or a truncate that lengthens the file and shrunk by one that cuts it (the pages past the end go, whatever their
//!   state: the bytes past the end of a file are not the file's). A VMO with a child (a private mapping of the file) cannot shrink, the kernel
//!   says BAD_STATE: it keeps its pages until a later change finds it free to, and the pages the cut touches are dropped as for any change. A request for a page wholly past the end of the file is failed (a mapper's
//!   PAGER fault, as Linux's SIGBUS past the end of a truncated file); a page that holds the end of the file is zero past it, which a growth
//!   keeps true by invalidating the page that held the old tail.
//! * **The cache has no cap of its own** (IOL3, OD410; Linux's page cache, and the creator pays, OD212): the pages are charged to `fsd`'s job, so what
//!   bounds the cache is the job's limit (whatever its ancestors allow), `memd`'s trims ([`Cache::trim_to`]) and the kernel's reclaim of clean pager
//!   pages. A cap is a test setting (`Cache::new(Some(n))`): the oldest supplied pages are decommitted after every request to stay within it (a
//!   later touch is a request), a dirty page is skipped (the next writeback cleans it). There is no count of files either.
//! * **A supply the job refuses drops clean pages and is tried once more** (`QUOTA` or `NO_MEMORY`): the oldest clean pages of the files that were
//!   never given out with WRITE (`ro_lru`: they cannot be dirty), then the rest (`lru`), at most `n + `[`RETRY_TRIM`]` tries (a bound on one
//!   fault's work, however many dirty pages the cache holds), never the pages asked for; no wait, no loop.
//! * **The commit writes back the files that may be dirty** (`maybe_dirty`: a notice, a read of a writable file, a protocol write), not every
//!   file with a writable VMO; a lost notice is covered by a sweep of all of them ([`Cache::sweep_all`]).
//! * **What is resident is a subset of what this table says**: whatever the kernel holds, the table lists, so an invalidation reaches every
//!   page that could be stale.

use crate::{Fs, FsError, NodeId};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use fsfmt::Device;

/// A page, as the kernel counts them.
pub const PAGE: u64 = 4096;

/// The most pages one supply moves.
pub const MAX_SUPPLY: u64 = 32;

/// The decommits a refused supply may make beyond the pages it asked for (IOL3): its trim's tries and the two give-backs of pages that moved before the
/// refusal, together at most `n + RETRY_TRIM` for a supply of `n` pages. A bound on one fault's work, not on anything the cache holds.
pub const RETRY_TRIM: usize = 64;

/// The kernel's `QUOTA` and `NO_MEMORY`: a supply refused for the job's limit or the machine's memory.
pub const QUOTA: i32 = -15;
pub const NO_MEMORY: i32 = -5;

/// A [`Source`]'s answer for bytes that are not here yet: not a failure, the request is made again.
pub const PENDING: i32 = i32::MIN;

/// What became of a request for pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Served {
    /// Supplied, or failed: nothing waits for it.
    Done,
    /// The file's bytes are not here yet ([`PENDING`]): serve it again.
    Pending,
}

/// The status a request for a page past the end of the file is failed with (the kernel's `INVALID_ARGS`).
pub const OUT_OF_RANGE: i32 = -4;

/// The kernel's `BAD_STATE`: from a decommit, "a dirty page or one in transit was kept"; from a shrink, "a child may still read the pages that would
/// go".
pub const BAD_STATE: i32 = -10;
/// The status of a decommit that kept a page.
pub const KEPT: i32 = BAD_STATE;

/// A refused kernel call: the kernel's status code, which `fsd` passes on as the reply's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagerError(pub i32);

/// What `pager_query_dirty` says of a file VMO (STR3): the kernel's size and time of the file (what a stream write or a mapped store made it, not yet in the file system) and the runs of dirty pages
/// asked about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirtyList {
    /// The content size now: the file's length as every reader of the VMO sees it.
    pub content_size: u64,
    /// The time of the last change, in nanoseconds (the kernel's clock as the server's: the time it was changed, not written back).
    pub modified_ns: u64,
    /// The dirty pages in the window, as runs `(first page, pages)` in order.
    pub runs: Vec<(u64, u64)>,
}

/// What `pager_writeback_done` says: the pages made clean, and the clean pages of the window that a job other than the VMO's still pays for (`unpaid`: the server drops them at once, as the writer's
/// charge is the writer's until then).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cleaned {
    pub clean: u64,
    pub unpaid: u64,
}

/// The kernel half, as `fsd` uses it: the calls on one file's VMO (a FILE VMO the server is the pager of, with `TRAP_DIRTY`: STR3, STR4). Nothing here touches a page that may be absent.
pub trait Pages {
    /// Make the VMO of `node`, `bytes` bytes of content (FILE | TRAP_DIRTY | WRITER_PAYS, the key the node id), none supplied (`pager_create_vmo`).
    fn create(&mut self, node: NodeId, bytes: u64) -> Result<(), PagerError>;
    /// The file is `bytes` long now (`vmo_set_content_size`): a cut drops the pages past it, whatever their state, and a growth is a hole the kernel fills with zeros.
    fn set_content_size(&mut self, node: NodeId, bytes: u64) -> Result<(), PagerError>;
    /// Move `data` (whole pages, at least one) in as the pages from `page` on (`pager_supply`, one call for the run).
    fn supply(&mut self, node: NodeId, page: u64, data: &[u8]) -> Result<(), PagerError>;
    /// The pager cannot supply `page`: its waiters fail with `status` (`pager_fail`).
    fn fail(&mut self, node: NodeId, page: u64, status: i32);
    /// Drop `count` pages from `page` on: the next touch asks again (`vmo_decommit`). The clean pages go; a dirty page or one in transit stays,
    /// and the call answers `KEPT` (the pager's only copy of its bytes).
    fn decommit(&mut self, node: NodeId, page: u64, count: u64) -> Result<(), PagerError>;
    /// The file's size and time, and the dirty pages in `count` pages from `page` (`pager_query_dirty`).
    fn dirty(&mut self, node: NodeId, page: u64, count: u64) -> Result<DirtyList, PagerError>;
    /// Put the dirty pages in the window in transit, and take write away from every mapping of them before returning
    /// (`pager_writeback_begin`). Returns how many.
    fn writeback_begin(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError>;
    /// The pages of the window still in transit are clean (`pager_writeback_done`); one stored to since is dirty again.
    fn writeback_done(&mut self, node: NodeId, page: u64, count: u64) -> Result<Cleaned, PagerError>;
    /// The writeback failed: the pages of the window still in transit are dirty again, with the grant they had (`pager_writeback_fail`). Returns how many.
    fn writeback_fail(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError>;
    /// The bytes of a page that is dirty or in transit (`vmo_read`: the page is there, the kernel keeps it).
    fn read_page(&mut self, node: NodeId, page: u64) -> Result<Vec<u8>, PagerError>;
    /// Leave for `count` pages from `page` (`pager_grant`): a write may dirty them. Returns the bytes granted.
    fn grant(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError>;
    /// Take the unspent grants of the window back (`pager_revoke`). Returns the bytes taken back.
    fn revoke(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError>;
    /// The writes waiting for leave over the pages fail with `status` (`pager_fail_grant`: a kernel status).
    fn fail_grant(&mut self, node: NodeId, page: u64, count: u64, status: i32);
}

/// The file's bytes, from the file system (`Fs::read`): up to `len` at `offset`, fewer at the end of the file. The error is the status to fail a
/// request with.
pub trait Source {
    fn read(&mut self, node: NodeId, offset: u64, len: usize) -> Result<Vec<u8>, i32>;
}

impl<D: Device> Source for Fs<D> {
    fn read(&mut self, node: NodeId, offset: u64, len: usize) -> Result<Vec<u8>, i32> {
        Fs::read(self, node, offset, len).map_err(|_| {
            if self.vol.pool.dev.missed() {
                PENDING
            } else {
                proto::file::status::IO_ERROR
            }
        })
    }
}

/// Why a write, a truncate or a writeback through the cache failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpError {
    /// The file system refused: the file and the cache are as they were (a failed writeback leaves its pages dirty).
    Fs(FsError),
    /// The kernel refused a call: after a change, a page that shows the old bytes stays listed, so the next change to it drops it.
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
    /// Pages written back to the file (dirty pages cleaned).
    pub writebacks: u64,
}

struct Entry {
    /// The pages the file has now: its length rounded up. A request for a page at or past this fails.
    pages: u64,
    /// The pages of the VMO (`pages`, at least one; behind it only after a resize the kernel refused).
    vmo_pages: u64,
    /// The pages supplied (or possibly supplied), each with the stamp of its supply.
    held: BTreeMap<u64, u64>,
    /// The page after the last run served: a request there reads ahead.
    next: u64,
}

/// The pages a file of `len` bytes has: its length rounded up (an empty file has none).
pub fn pages_for(len: u64) -> u64 {
    len.div_ceil(PAGE)
}

/// What the bytes of a changed range now are: `data` at `offset`, zeros anywhere else (a write's gap, a growth).
pub struct Patch<'a> {
    pub offset: u64,
    pub data: &'a [u8],
}

impl Patch<'_> {
    /// Zeros (a truncate).
    pub const ZEROS: Patch<'static> = Patch {
        offset: 0,
        data: &[],
    };

    /// The new bytes of `[from, to)`.
    pub fn bytes(&self, from: u64, to: u64) -> Vec<u8> {
        let mut v = vec![0u8; (to - from) as usize];
        let (lo, hi) = (
            from.max(self.offset),
            to.min(self.offset + self.data.len() as u64),
        );
        if lo < hi {
            v[(lo - from) as usize..(hi - from) as usize].copy_from_slice(
                &self.data[(lo - self.offset) as usize..(hi - self.offset) as usize],
            );
        }
        v
    }
}

/// Stamp to (file, page): the oldest first.
type Lru = BTreeMap<u64, (NodeId, u64)>;

/// The list a page of `node` is on: the pages of a file that was given out with WRITE are on `rw`, every other file's on `ro`.
fn lru_pick<'a>(
    writable: &BTreeSet<NodeId>,
    ro: &'a mut Lru,
    rw: &'a mut Lru,
    node: NodeId,
) -> &'a mut Lru {
    if writable.contains(&node) {
        rw
    } else {
        ro
    }
}

pub struct Cache {
    /// The most resident pages, if there is a cap (a test setting): none is the usual.
    cap: Option<usize>,
    read_ahead: u64,
    tick: u64,
    resident: usize,
    files: BTreeMap<NodeId, Entry>,
    /// The files whose VMO has been given out with WRITE: the only ones that can have a dirty page.
    writable: BTreeSet<NodeId>,
    /// The pages of the files that were never given out with WRITE (they cannot be dirty), oldest first.
    ro_lru: Lru,
    /// The pages of the files in `writable`, oldest first. A page is on exactly one of the two.
    lru: Lru,
    /// The writable files that may have a dirty page: the only ones a writeback looks at. A node is put in by a notice, a read of the file, or a
    /// change by the server's own write ([`Self::note_dirty`]); a writeback that finds no dirty page takes it out.
    maybe_dirty: BTreeSet<NodeId>,
    /// A notice may have been lost: the next `writeback_all` looks at every writable file once.
    sweep: bool,
    stats: Stats,
}

impl Cache {
    /// A cache with no cap of its own (`None`: the job, `memd` and the kernel bound it), or one of at most `cap` resident pages.
    pub fn new(cap: Option<usize>) -> Cache {
        Cache {
            cap,
            read_ahead: 0,
            tick: 0,
            resident: 0,
            files: BTreeMap::new(),
            writable: BTreeSet::new(),
            ro_lru: BTreeMap::new(),
            lru: BTreeMap::new(),
            maybe_dirty: BTreeSet::new(),
            sweep: false,
            stats: Stats::default(),
        }
    }

    /// Read `pages` ahead of a mapper that goes through a file in order (at most a quarter of the cap, if there is one).
    pub fn with_read_ahead(mut self, pages: u64) -> Cache {
        self.read_ahead = pages
            .min(self.cap.map_or(u64::MAX, |c| c as u64 / 4))
            .min(MAX_SUPPLY);
        self
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Pages the table says are resident.
    pub fn resident(&self) -> usize {
        self.resident
    }

    pub fn cap(&self) -> Option<usize> {
        self.cap
    }

    /// Is the cache over its cap (dirty pages cannot be dropped: a writeback makes them droppable)? Never, with no cap.
    pub fn over_cap(&self) -> bool {
        self.cap.is_some_and(|c| self.resident > c)
    }

    pub fn files(&self) -> usize {
        self.files.len()
    }

    /// A handle of `node`'s VMO that may write has been (or is about to be) given out: its pages can go dirty, so a writeback looks at them.
    pub fn set_writable(&mut self, node: NodeId) {
        if !self.files.contains_key(&node) {
            return;
        }
        if self.writable.insert(node) {
            // (its resident pages can be dirty from now on: they go to the list of the files that may have dirty pages, keeping their stamps. They
            // come back only when the VMO is closed)
            if let Some(e) = self.files.get(&node) {
                for (&page, &stamp) in &e.held {
                    self.ro_lru.remove(&stamp);
                    self.lru.insert(stamp, (node, page));
                }
            }
        }
    }

    /// `node`'s VMO may have a dirty page (a WRITEBACK notice for it, a read of it by a client, a change the server itself made to it): the next
    /// writeback looks. Nothing for a file whose VMO was never given out with WRITE.
    pub fn note_dirty(&mut self, node: NodeId) {
        if self.writable.contains(&node) {
            self.maybe_dirty.insert(node);
        }
    }

    /// A notice may have been lost (the pager's channel was full): the next `writeback_all` looks at every file whose VMO can be dirty, once.
    pub fn sweep_all(&mut self) {
        self.sweep = true;
    }

    /// Can `node`'s VMO have a dirty page?
    pub fn is_writable(&self, node: NodeId) -> bool {
        self.writable.contains(&node)
    }

    /// Does `node` have a VMO?
    pub fn has(&self, node: NodeId) -> bool {
        self.files.contains_key(&node)
    }

    /// The pages `node`'s file has, as the cache knows (None without a VMO).
    pub fn pages(&self, node: NodeId) -> Option<u64> {
        self.files.get(&node).map(|e| e.pages)
    }

    /// The pages of `node`'s VMO (None without one).
    pub fn vmo_pages(&self, node: NodeId) -> Option<u64> {
        self.files.get(&node).map(|e| e.vmo_pages)
    }

    /// The pages of `node` the table says are resident, in order.
    pub fn held(&self, node: NodeId) -> Vec<u64> {
        self.files
            .get(&node)
            .map(|e| e.held.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Make `node`'s VMO if it has none, for a file of `len` bytes. `Err` with nothing made when the kernel refuses (the job's objects or kernel
    /// bytes: there is no count of files of the cache's own).
    pub fn open<P: Pages>(&mut self, p: &mut P, node: NodeId, len: u64) -> Result<(), PagerError> {
        if self.files.contains_key(&node) {
            return Ok(());
        }
        let vmo_pages = pages_for(len).max(1);
        p.create(node, vmo_pages)?;
        self.files.insert(
            node,
            Entry {
                pages: pages_for(len),
                vmo_pages,
                held: BTreeMap::new(),
                next: 0,
            },
        );
        Ok(())
    }

    /// Let `node`'s VMO go, if it can go leaving nothing behind: cut to one page, that page dropped (somebody who kept a handle keeps nothing). `true`:
    /// it is forgotten, and the caller closes its handle. `false`: it stays, with its handle, because something still hangs on it: a child (a holder
    /// of READ may make a private one and map it, and its faults ask this pager; a VMO with a child does not shrink), or a page stored to since the
    /// writeback. The caller has written the dirty pages back. `true` for a file with no VMO.
    pub fn close<P: Pages>(&mut self, p: &mut P, node: NodeId) -> bool {
        let Some(e) = self.files.get_mut(&node) else {
            return true;
        };
        let was = e.vmo_pages;
        // (a shrink drops a page whatever its state, so what was stored to since the writeback is looked for first)
        if !p.dirty_runs(node, 0, was).is_ok_and(|runs| runs.is_empty()) {
            return false;
        }
        // (the kernel is asked about children by a shrink, so a VMO of one page is grown first)
        if was == 1 {
            if p.resize(node, 2).is_err() {
                return false;
            }
            e.vmo_pages = 2;
        }
        if p.resize(node, 1).is_err() {
            return false;
        }
        // (the pages past the first went, whatever their state)
        e.vmo_pages = 1;
        let gone: Vec<u64> = e.held.range(1..).map(|(&pg, _)| pg).collect();
        for pg in gone {
            if let Some(stamp) = e.held.remove(&pg) {
                lru_pick(&self.writable, &mut self.ro_lru, &mut self.lru, node).remove(&stamp);
                self.resident -= 1;
            }
        }
        if p.decommit(node, 0, 1).is_err() {
            // (page 0 went dirty since the writeback: it stays, and the VMO is its old length again)
            if p.resize(node, was).is_ok() {
                e.vmo_pages = was;
            }
            return false;
        }
        if let Some(stamp) = e.held.remove(&0) {
            lru_pick(&self.writable, &mut self.ro_lru, &mut self.lru, node).remove(&stamp);
            self.resident -= 1;
        }
        self.files.remove(&node);
        self.writable.remove(&node);
        self.maybe_dirty.remove(&node);
        true
    }

    /// Give up `node`'s dirty pages: they are marked clean and never written. For a file nobody can read again (unlinked, and nobody holds it) whose
    /// writeback the file system would not take.
    pub fn discard<P: Pages>(&mut self, p: &mut P, node: NodeId) {
        if let Some(e) = self.files.get(&node) {
            let pages = e.vmo_pages;
            let _ = p.writeback_begin(node, 0, pages);
            let _ = p.writeback_done(node, 0, pages);
        }
    }

    /// After the file system changed the bytes `[from, to)` of `node` (a write, a truncate, a growth: `from` is the old end of the file when the
    /// file grew, so that the page that held the old tail, zero past it, is supplied again) and left the file `new_len` long: size the VMO to the
    /// file, drop the pages the range touches so the next touch asks and is served the new bytes, and note how many pages the file has. A page the
    /// kernel keeps (it went dirty since the writeback before the change) is given `patch`'s bytes for the range instead. Nothing for a file with
    /// no VMO.
    pub fn changed<P: Pages>(
        &mut self,
        p: &mut P,
        node: NodeId,
        (from, to): (u64, u64),
        new_len: u64,
        patch: &Patch,
    ) -> Result<(), PagerError> {
        let Some(e) = self.files.get_mut(&node) else {
            return Ok(());
        };
        if self.writable.contains(&node) {
            // (a page the kernel kept, dirty, is given the new bytes and stays dirty: the next writeback looks)
            self.maybe_dirty.insert(node);
        }
        e.pages = pages_for(new_len);
        let want = e.pages.max(1);
        let mut result = Ok(());
        if want > e.vmo_pages {
            p.resize(node, want)?;
            e.vmo_pages = want;
        } else if want < e.vmo_pages {
            match p.resize(node, want) {
                Ok(()) => {
                    // (the pages past the new end went, whatever their state)
                    e.vmo_pages = want;
                    let cut: Vec<u64> = e.held.range(want..).map(|(&pg, _)| pg).collect();
                    for q in cut {
                        if let Some(stamp) = e.held.remove(&q) {
                            lru_pick(&self.writable, &mut self.ro_lru, &mut self.lru, node)
                                .remove(&stamp);
                            self.resident -= 1;
                            self.stats.invalidations += 1;
                        }
                    }
                }
                // a child (a private mapping of the file) may still read the pages that would go: the VMO keeps its length, the file's length says
                // which pages are there (a request past it is failed: a mapper's PAGER fault), and the pages the cut touches are dropped below
                Err(PagerError(BAD_STATE)) => {}
                Err(err) => result = Err(err),
            }
        }
        debug_assert!(to > from, "a range of bytes that changed");
        let first = from / PAGE;
        let last = to.div_ceil(PAGE).min(e.vmo_pages); // (exclusive)
        let hit: Vec<u64> = e.held.range(first..last).map(|(&pg, _)| pg).collect();
        let mut at = 0;
        while at < hit.len() {
            // one call for a run of neighbours
            let mut end = at + 1;
            while end < hit.len() && hit[end] == hit[end - 1] + 1 {
                end += 1;
            }
            let (pg, count) = (hit[at], (end - at) as u64);
            let dropped = match p.decommit(node, pg, count) {
                Ok(()) => hit[at..end].to_vec(),
                Err(PagerError(KEPT)) => {
                    // the clean ones went; a dirty one stays and gets the new bytes
                    match Self::keep_dirty(p, node, (pg, count), (from, to), patch) {
                        Ok(gone) => gone,
                        Err((gone, err)) => {
                            result = Err(err);
                            gone
                        }
                    }
                }
                Err(err) => {
                    result = Err(err);
                    Vec::new()
                }
            };
            for q in dropped {
                if let Some(stamp) = e.held.remove(&q) {
                    lru_pick(&self.writable, &mut self.ro_lru, &mut self.lru, node).remove(&stamp);
                    self.resident -= 1;
                    self.stats.invalidations += 1;
                }
            }
            at = end;
        }
        result
    }

    /// A decommit of `run` answered `KEPT`: the clean pages are gone and the dirty ones stay. Store the new bytes of `range` into each dirty page,
    /// and decommit the others one by one. The pages that are gone, or the ones that are and the error of the rest.
    #[allow(clippy::type_complexity)]
    fn keep_dirty<P: Pages>(
        p: &mut P,
        node: NodeId,
        (pg, count): (u64, u64),
        (from, to): (u64, u64),
        patch: &Patch,
    ) -> Result<Vec<u64>, (Vec<u64>, PagerError)> {
        let dirty = p.dirty_runs(node, pg, count).map_err(|e| (Vec::new(), e))?;
        let is_dirty = |q: u64| dirty.iter().any(|&(a, n)| q >= a && q < a + n);
        let mut gone = Vec::new();
        let mut err = None;
        for q in pg..pg + count {
            if is_dirty(q) {
                let (lo, hi) = (from.max(q * PAGE), to.min((q + 1) * PAGE));
                if lo < hi {
                    if let Err(e) = p.write_bytes(node, lo, &patch.bytes(lo, hi)) {
                        err = Some(e);
                    }
                }
            } else {
                match p.decommit(node, q, 1) {
                    Ok(()) => gone.push(q),
                    Err(e) => err = Some(e),
                }
            }
        }
        match err {
            None => Ok(gone),
            Some(e) => Err((gone, e)),
        }
    }

    /// A request for `page` of `node` arrived: [`Self::serve_run`] of one page.
    pub fn serve<P: Pages, S: Source>(
        &mut self,
        p: &mut P,
        src: &mut S,
        node: NodeId,
        page: u64,
    ) -> Served {
        self.serve_run(p, src, node, page, 1)
    }

    /// A request for `count` pages of `node` from `page` on: read them from the file and supply them, then keep the cache within its
    /// cap. A page past the end of the file, or one the file cannot read, fails its waiters. A file read in order gets the pages
    /// ahead too. [`Served::Pending`]: the bytes are on their way; what was not yet supplied is served when asked again.
    pub fn serve_run<P: Pages, S: Source>(
        &mut self,
        p: &mut P,
        src: &mut S,
        node: NodeId,
        page: u64,
        count: u64,
    ) -> Served {
        let Some(e) = self.files.get(&node) else {
            return Served::Done;
        };
        let count = count.max(1);
        let asked_end = page.saturating_add(count);
        let mut end = asked_end.min(e.pages);
        if end == asked_end && self.read_ahead > 0 && page == e.next && page > 0 {
            let most = e.pages.min(page.saturating_add(self.read_ahead));
            while end < most && !e.held.contains_key(&end) {
                end += 1;
            }
        }
        let mut at = page;
        while at < end {
            let n = (end - at).min(MAX_SUPPLY);
            if self.serve_pages(p, src, node, at, n, asked_end) == Served::Pending {
                return Served::Pending;
            }
            at += n;
        }
        self.stats.requests += 1;
        // (the pages asked for past the end of the file: at most a supply's worth of them is failed one by one, and the kernel asks
        // for no range past the VMO's end)
        for past in at.max(page)..asked_end.min(at.max(page).saturating_add(MAX_SUPPLY)) {
            p.fail(node, past, OUT_OF_RANGE);
        }
        if let Some(e) = self.files.get_mut(&node) {
            e.next = at;
        }
        Served::Done
    }

    /// One run of a request: `n` pages of the file from `page` on, one supply. A failure fails those of them before `asked_end`.
    fn serve_pages<P: Pages, S: Source>(
        &mut self,
        p: &mut P,
        src: &mut S,
        node: NodeId,
        page: u64,
        n: u64,
        asked_end: u64,
    ) -> Served {
        let bytes = (n * PAGE) as usize;
        let mut buf = vec![0u8; bytes];
        // (a run that reaches past what was asked: if it fails, what was asked is tried alone)
        let ahead = page < asked_end && page + n > asked_end;
        let fail = |p: &mut P, status: i32| {
            for q in page..(page + n).min(asked_end) {
                p.fail(node, q, status);
            }
        };
        match src.read(node, page * PAGE, bytes) {
            Ok(d) => {
                let len = d.len().min(bytes);
                buf[..len].copy_from_slice(&d[..len]);
            }
            Err(PENDING) => return Served::Pending,
            Err(_) if ahead => {
                return self.serve_pages(p, src, node, page, asked_end - page, asked_end)
            }
            Err(status) => {
                fail(p, status);
                return Served::Done;
            }
        }
        let mut supplied = p.supply(node, page, &buf);
        if let (Err(PagerError(QUOTA | NO_MEMORY)), false) = (supplied, ahead) {
            // (the job's limit, or the machine's memory: drop the oldest clean pages the cache holds and try once more. Pages that did move stay
            // moved: make sure none is left that the table does not list. A run that reaches past what was asked does not: what was asked is tried
            // alone first, below, and that one drops pages if it must)
            let _ = p.decommit(node, page, n);
            let before = self.resident;
            self.trim_down(
                p,
                Some((node, page, page + n)),
                self.resident.saturating_sub(n as usize),
                // (the decommits of one refused supply, the two give-backs of pages that moved included, are at most `n + RETRY_TRIM`)
                (n as usize + RETRY_TRIM).saturating_sub(2),
            );
            if self.resident < before {
                supplied = p.supply(node, page, &buf);
            }
        }
        if let Err(err) = supplied {
            // (pages that did move stay moved: make sure none is left that the table does not list)
            let _ = p.decommit(node, page, n);
            if ahead {
                return self.serve_pages(p, src, node, page, asked_end - page, asked_end);
            }
            fail(p, err.0);
            return Served::Done;
        }
        let Some(e) = self.files.get_mut(&node) else {
            return Served::Done;
        };
        for q in page..page + n {
            self.stats.supplies += 1;
            self.tick += 1;
            let list = lru_pick(&self.writable, &mut self.ro_lru, &mut self.lru, node);
            if let Some(old) = e.held.insert(q, self.tick) {
                // (the kernel had dropped it)
                list.remove(&old);
            } else {
                self.resident += 1;
            }
            list.insert(self.tick, (node, q));
        }
        self.trim(p, Some((node, page, page + n)));
        Served::Done
    }

    /// Decommit the oldest pages until the cache is within its cap (nothing with no cap), never `keep` (the pages just supplied: dropping them would
    /// leave their reader to ask again for ever when the rest are dirty). A page the kernel keeps (dirty, or in transit) is skipped and counts as the
    /// newest: the next writeback makes it clean, and a later trim drops it. Any other refusal also skips the page. The cache can stay over its cap by
    /// the dirty pages (`over_cap`: the server writes them back). At most one supply's worth and [`RETRY_TRIM`] tries.
    pub fn trim<P: Pages>(&mut self, p: &mut P, keep: Option<(NodeId, u64, u64)>) {
        if let Some(cap) = self.cap {
            self.trim_down(p, keep, cap, MAX_SUPPLY as usize + RETRY_TRIM);
        }
    }

    /// Decommit the oldest clean pages until at most `target` are resident (T322: `memd` asks a pager to trim when memory is short; the cap is not
    /// changed). The pages the kernel keeps (dirty, or in transit) stay, so the cache can be above `target` by them. Returns the pages released. There is
    /// no bound on the tries: the caller has written the dirty pages back, and the work is the pages released.
    pub fn trim_to<P: Pages>(&mut self, p: &mut P, target: usize) -> usize {
        let before = self.resident;
        self.trim_down(p, None, target, usize::MAX);
        before - self.resident
    }

    /// Decommit pages, the oldest of the files that cannot have a dirty page first, then the oldest of the rest, until at most `target` are resident or
    /// `budget` pages were tried (a page tried and not dropped goes to the newest end of its list, and each page is tried once at most). `keep`: the
    /// pages `first..end` of a file, which are not dropped.
    fn trim_down<P: Pages>(
        &mut self,
        p: &mut P,
        keep: Option<(NodeId, u64, u64)>,
        target: usize,
        budget: usize,
    ) {
        // (a page tried and not dropped goes to the newest end with a stamp past `start`: it is not tried again in this call)
        let start = self.tick;
        let mut tries = budget;
        while self.resident > target && tries > 0 {
            tries -= 1;
            let old = |l: &Lru| l.first_key_value().is_some_and(|(&st, _)| st <= start);
            let ro = old(&self.ro_lru);
            if !ro && !old(&self.lru) {
                break;
            }
            let list = if ro { &mut self.ro_lru } else { &mut self.lru };
            let Some((&stamp, &(node, page))) = list.iter().next() else {
                break;
            };
            list.remove(&stamp);
            let kept = keep.is_some_and(|(n, a, b)| n == node && page >= a && page < b);
            if kept || p.decommit(node, page, 1).is_err() {
                // (it stays in the table: dropping it would let a stale page hide from the next invalidation)
                self.tick += 1;
                let list = if ro { &mut self.ro_lru } else { &mut self.lru };
                list.insert(self.tick, (node, page));
                if let Some(e) = self.files.get_mut(&node) {
                    e.held.insert(page, self.tick);
                }
                continue;
            }
            if let Some(e) = self.files.get_mut(&node) {
                e.held.remove(&page);
            }
            self.resident -= 1;
            self.stats.evictions += 1;
        }
    }

    /// Write `node`'s dirty pages back to the file: each page in the runs the kernel lists goes in transit (a store meanwhile faults and makes
    /// it dirty again), is read, and is written to the file system up to the file's length; the pages written are then made clean. A page the
    /// file system would not take is stored back (so it is dirty again) and the error is returned after the rest were written. Returns the pages
    /// cleaned. Nothing for a file with no VMO.
    pub fn writeback<D: Device, P: Pages>(
        &mut self,
        p: &mut P,
        fs: &mut Fs<D>,
        node: NodeId,
    ) -> Result<u64, OpError> {
        let Some(e) = self.files.get(&node) else {
            return Ok(0);
        };
        let runs = p.dirty_runs(node, 0, e.vmo_pages).map_err(OpError::Pager)?;
        if runs.is_empty() {
            // (nothing dirty, and the look reached the VMO's end, which makes the kernel announce the next page to go dirty: the file leaves the set)
            self.maybe_dirty.remove(&node);
            return Ok(0);
        }
        let len = fs.size(node).map_err(OpError::Fs)?;
        // (from here the kernel's page states change: an operation that has missed a block must not start)
        if !fs.vol.pool.dev.commit_point() {
            return Err(OpError::Fs(FsError::Io));
        }
        let mut cleaned = 0;
        let mut failure = None;
        for (page, count) in runs {
            p.writeback_begin(node, page, count)
                .map_err(OpError::Pager)?;
            let mut written = Vec::new();
            for pg in page..page + count {
                match Self::write_page(p, fs, node, pg, len) {
                    Ok(()) => written.push(pg),
                    Err(err) => {
                        failure.get_or_insert(err);
                    }
                }
            }
            // one call for each run of pages that reached the file
            let mut at = 0;
            while at < written.len() {
                let mut end = at + 1;
                while end < written.len() && written[end] == written[end - 1] + 1 {
                    end += 1;
                }
                match p.writeback_done(node, written[at], (end - at) as u64) {
                    Ok(n) => cleaned += n,
                    Err(err) => {
                        failure.get_or_insert(OpError::Pager(err));
                    }
                }
                at = end;
            }
            // a page wholly past the end of the file (a VMO that a child kept long, and a store after the cut) holds nothing of the file: now
            // clean, it goes
            for &pg in written.iter().filter(|&&pg| pg * PAGE >= len) {
                if p.decommit(node, pg, 1).is_ok() {
                    if let Some(stamp) = self.files.get_mut(&node).and_then(|e| e.held.remove(&pg))
                    {
                        lru_pick(&self.writable, &mut self.ro_lru, &mut self.lru, node)
                            .remove(&stamp);
                        self.resident -= 1;
                    }
                }
            }
        }
        self.stats.writebacks += cleaned;
        match failure {
            None => Ok(cleaned),
            Some(err) => Err(err),
        }
    }

    /// One page of a writeback: its bytes to the file (up to `len`: what a mapper stored past the end of the file is not the file's); if the file
    /// system refuses, the page is stored back so it is dirty again.
    fn write_page<D: Device, P: Pages>(
        p: &mut P,
        fs: &mut Fs<D>,
        node: NodeId,
        pg: u64,
        len: u64,
    ) -> Result<(), OpError> {
        let data = p.read_page(node, pg).map_err(OpError::Pager)?;
        let n = len.saturating_sub(pg * PAGE).min(PAGE) as usize;
        if n == 0 {
            return Ok(());
        }
        let err = match fs.write(node, pg * PAGE, &data[..n.min(data.len())]) {
            Ok(w) if w == n => return Ok(()),
            Ok(_) => OpError::Fs(FsError::NoSpace),
            Err(e) => OpError::Fs(e),
        };
        // (there is no way to say "dirty again" without bytes: the page's own are stored back)
        p.write_bytes(node, pg * PAGE, &data)
            .map_err(OpError::Pager)?;
        Err(err)
    }

    /// `writeback` for every file whose VMO may have dirty pages (the commit interval, `Sync`, the end): the files of `maybe_dirty`, or every file
    /// that can be dirty once after [`Self::sweep_all`]. The first error, after every file was tried.
    pub fn writeback_all<D: Device, P: Pages>(
        &mut self,
        p: &mut P,
        fs: &mut Fs<D>,
    ) -> Result<u64, OpError> {
        let nodes: Vec<NodeId> = if core::mem::take(&mut self.sweep) {
            self.writable.iter().copied().collect()
        } else {
            self.maybe_dirty.iter().copied().collect()
        };
        let mut cleaned = 0;
        let mut failure = None;
        for node in nodes {
            match self.writeback(p, fs, node) {
                Ok(n) => cleaned += n,
                Err(err) => {
                    failure.get_or_insert(err);
                }
            }
        }
        match failure {
            None => Ok(cleaned),
            Some(err) => Err(err),
        }
    }

    /// `Fs::write` through the cache: the file's dirty pages are written back first (so the write lands on the newest bytes, and a page is not
    /// dropped that the disk lacks), then the file system writes (blocks, quota and `NO_SPACE` as before), then the pages the write touched are
    /// invalidated. A file with no VMO costs the file system's write and nothing else.
    pub fn write<D: Device, P: Pages>(
        &mut self,
        p: &mut P,
        fs: &mut Fs<D>,
        node: NodeId,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, OpError> {
        if !self.has(node) {
            return fs.write(node, offset, data).map_err(OpError::Fs);
        }
        self.writeback(p, fs, node)?;
        let old = fs.size(node).map_err(OpError::Fs)?;
        let n = fs.write(node, offset, data).map_err(OpError::Fs)?;
        if n > 0 {
            let len = fs.size(node).map_err(OpError::Fs)?;
            let patch = Patch {
                offset,
                data: &data[..n],
            };
            // (a write past the end leaves a gap of zeros, and the page that held the old tail is zero past it no longer)
            self.changed(p, node, (offset.min(old), offset + n as u64), len, &patch)
                .map_err(OpError::Pager)?;
        }
        Ok(n)
    }

    /// `Fs::set_size` through the cache: the dirty pages are written back, the file system's, then the VMO is sized to the file and the pages
    /// that held the old tail (a shrink) or the page that held it (a growth) are dropped.
    pub fn set_size<D: Device, P: Pages>(
        &mut self,
        p: &mut P,
        fs: &mut Fs<D>,
        node: NodeId,
        size: u64,
    ) -> Result<(), OpError> {
        if !self.has(node) {
            return fs.set_size(node, size).map_err(OpError::Fs);
        }
        self.writeback(p, fs, node)?;
        let old = fs.size(node).map_err(OpError::Fs)?;
        fs.set_size(node, size).map_err(OpError::Fs)?;
        if size != old {
            self.changed(p, node, (size.min(old), size.max(old)), size, &Patch::ZEROS)
                .map_err(OpError::Pager)?;
        }
        Ok(())
    }
}
