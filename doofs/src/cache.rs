//! `fsd`'s page cache (T316; OS-ARCHITECTURE sections 6.3 and 12, the FS-SPEC amendment of 2026-12-01, OD212, OD234): one pager VMO per file
//! that has been given out (`GetVmo`), whose pages `fsd` supplies from the file's blocks when a reader (a mapping in a client, or a kernel copy
//! into one) touches a page nobody has supplied. This module is the pure half: what is resident, what a request, a write, a truncate and the cap
//! do to it, behind two narrow traits (the kernel's pager calls, and the file's bytes) so that a host model can stand in for both.
//!
//! **The rules it keeps** (each is a test in `doofs/tests/cache.rs`):
//!
//! * **A page the disk lacks is never dropped.** A page is *clean* (a copy of what the file's blocks hold) or *dirty* (a stream write or a store through a mapping made it newer than the
//!   disk: the kernel keeps it and says so, PG2). Since STR10 the VMO is a **file VMO with `TRAP_DIRTY`** (STR3, STR4): a page goes dirty only with the server's grant, so every dirty page has
//!   blocks promised for it (`Fs::reserve_pages`, `doofs::grants`), and `write_back` writes the dirty pages of one grant in **one transaction** (`Fs::write_runs`, the file system's own
//!   copy-on-write commit: the power-cut harness and `fsck.doofs` do not know the cache exists), then makes them clean. The size and the time of the file are the kernel's until then
//!   (`pager_query_dirty`'s header). A write that the file system refuses puts its pages back dirty (`pager_writeback_fail`): nothing is lost and nothing is dropped.
//!   There is no write through the cache and no invalidation: a client's bytes go into the VMO through its stream, and nothing else writes to the file's blocks.
//! * **A cut is the server's call** (`Cache::set_size`: the file system's size, then `vmo_set_content_size`): the kernel drops the pages past it and the page that held the old end is dropped here.
//! * **`fsd` never touches a page of its own VMOs that may be absent.** A thread that touches an unsupplied page of a VMO it is the pager of waits
//!   for itself. `fsd` is one thread, and the kernel may drop a clean page of a pager's VMO at any time (OD236), so it cannot know a clean page
//!   is there: it reads a file's bytes from the file system (`Source`) and never through its VMO. What it does to a VMO is supply (a page moved
//!   in from an anonymous VMO), decommit, fail and resize, none of which touches a page; the one exception is a dirty page, which the kernel
//!   never drops (`read_page` for the writeback).
//! * **A page is supplied when it is asked for, once per request** (the kernel asks once however many threads wait), zero padded past the end
//!   of the file. A request for a page this table thinks is resident means the kernel dropped it: it is supplied again. Neighbours go in **runs**
//!   of one supply (SIO3): all the pages a request names, and, for a file read in order, up to [`Cache::with_read_ahead`]'s pages that are not
//!   yet resident.
//! * **A request whose bytes are still on their way is not answered** (SIO3, [`Served::Pending`]): nothing is supplied or failed, and the caller
//!   asks again.
//! * **The VMO's content size is the file's length** (STR3): the kernel keeps it, a stream write grows it, a request for a page at or past it is never made, and a page above the watermark is the
//!   kernel's zeros. A request for a page the file system does not have yet (below the content size, a growth not written back) is failed.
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

use crate::{Fs, FsError, NodeId, Reservation};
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
    fn writeback_done(
        &mut self,
        node: NodeId,
        page: u64,
        count: u64,
    ) -> Result<Cleaned, PagerError>;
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
    /// The pages the file has in the file system now: its length rounded up. A request for a page at or past this fails (the kernel asks for none above the file's watermark).
    pages: u64,
    /// The pages supplied (or possibly supplied), each with the stamp of its supply.
    held: BTreeMap<u64, u64>,
    /// The page after the last run served: a request there reads ahead.
    next: u64,
}

/// The pages a file of `len` bytes has: its length rounded up (an empty file has none).
pub fn pages_for(len: u64) -> u64 {
    len.div_ceil(PAGE)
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
        p.create(node, len)?;
        self.files.insert(
            node,
            Entry {
                pages: pages_for(len),
                held: BTreeMap::new(),
                next: 0,
            },
        );
        Ok(())
    }

    /// Forget `node`'s VMO: nobody holds the file (the kernel said NO_HOLDERS) and its dirty pages were written back, so the caller closes its handle and the kernel drops the pages with the VMO
    /// (STR10: no shrink and no probe). Nothing for a file with no VMO.
    pub fn close(&mut self, node: NodeId) {
        let Some(e) = self.files.remove(&node) else {
            return;
        };
        for (_, stamp) in e.held {
            lru_pick(&self.writable, &mut self.ro_lru, &mut self.lru, node).remove(&stamp);
            self.resident -= 1;
        }
        self.writable.remove(&node);
        self.maybe_dirty.remove(&node);
    }

    /// The file system has `len` bytes of `node` now (a writeback grew it): a request for a page below that is served from the file.
    pub fn grown(&mut self, node: NodeId, len: u64) {
        if let Some(e) = self.files.get_mut(&node) {
            e.pages = pages_for(len);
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

    /// The kernel's size and time of `node`'s file, as they are now: what a stream write or a mapped store made them, not yet in the file system (`pager_query_dirty`'s header; STAT, FSTAT and
    /// the figures a query takes into the inode answer from it). `None` for a file with no VMO.
    pub fn figures<P: Pages>(
        &mut self,
        p: &mut P,
        node: NodeId,
    ) -> Option<Result<(u64, u64), PagerError>> {
        if !self.files.contains_key(&node) {
            return None;
        }
        Some(p.dirty(node, 0, 1).map(|l| (l.content_size, l.modified_ns)))
    }

    /// One writeback transaction (STR10): the dirty pages in the window of `count` pages from `page` (the pages of one grant, at most [`MAX_RUN_PAGES`] of them) are put in transit, read, and written to
    /// the file in **one** transaction with the blocks of `promise` (`Fs::write_runs`), then made clean. The caller has taken the grant's unspent pages back (`Pages::revoke`), so what the kernel lists is
    /// what stays to be written. The bytes past the content size are not the file's and are not written. Returns what was done and what is left of the promise (the caller gives it back). On
    /// an error the pages are dirty again (`writeback_fail`), nothing changed in the file system, and the promise comes back whole: `Err((error, promise))`.
    #[allow(clippy::type_complexity)]
    pub fn write_back<D: Device, P: Pages>(
        &mut self,
        p: &mut P,
        fs: &mut Fs<D>,
        node: NodeId,
        (page, count): (u64, u64),
        promise: Reservation,
        wall: u64,
    ) -> Result<(Back, Reservation), (OpError, Reservation)> {
        if !self.files.contains_key(&node) {
            return Ok((Back::default(), promise));
        }
        let list = match p.dirty(node, page, count) {
            Ok(l) => l,
            Err(e) => return Err((OpError::Pager(e), promise)),
        };
        let size = list.content_size;
        let mut back = Back {
            size,
            modified_ns: list.modified_ns,
            ..Back::default()
        };
        if list.runs.is_empty() {
            return Ok((back, promise));
        }
        // (from here the kernel's page states change: an operation that has missed a block must not start)
        if !fs.vol.pool.dev.commit_point() {
            return Err((OpError::Fs(FsError::Io), promise));
        }
        let mut begun: Vec<(u64, u64)> = Vec::new();
        let mut data: Vec<(u64, Vec<u8>)> = Vec::new();
        let undo = |p: &mut P, begun: &[(u64, u64)]| {
            for &(a, n) in begun {
                let _ = p.writeback_fail(node, a, n);
            }
        };
        for &(a, n) in &list.runs {
            if let Err(e) = p.writeback_begin(node, a, n) {
                undo(p, &begun);
                return Err((OpError::Pager(e), promise));
            }
            begun.push((a, n));
            let mut bytes = Vec::new();
            for pg in a..a + n {
                match p.read_page(node, pg) {
                    Ok(d) => bytes.extend_from_slice(&d),
                    Err(e) => {
                        undo(p, &begun);
                        return Err((OpError::Pager(e), promise));
                    }
                }
            }
            // (the last page holds the end of the file: the bytes past it are not the file's, so the size stays what the file is)
            let keep = size.saturating_sub(a * PAGE).min(n * PAGE) as usize;
            bytes.truncate(keep);
            if !bytes.is_empty() {
                data.push((a * PAGE, bytes));
            }
        }
        let runs: Vec<(u64, &[u8])> = data.iter().map(|(o, d)| (*o, d.as_slice())).collect();
        if list.modified_ns != 0 {
            // (the file's time is the kernel's time of the change, on the wall clock `wall` is the offset to)
            fs.set_time(list.modified_ns.saturating_add(wall));
        }
        let (written, left) = match fs.write_runs(node, &runs, promise) {
            Ok(r) => r,
            Err((e, promise)) => {
                undo(p, &begun);
                return Err((OpError::Fs(e), promise));
            }
        };
        back.bytes = written as u64;
        back.transactions = u64::from(!runs.is_empty());
        for &(a, n) in &begun {
            // (a refused `done` leaves the pages in transit, which the next writeback's `begin` takes again: the file has the bytes)
            if let Ok(c) = p.writeback_done(node, a, n) {
                back.cleaned += c.clean;
                back.unpaid += c.unpaid;
                if c.unpaid > 0 {
                    // (clean pages that a writer still pays for are dropped at once, which credits the writer; the next touch asks again)
                    let _ = p.decommit(node, a, n);
                    self.forget_range(node, a, a + n);
                } else {
                    // (clean pages the kernel holds: the table lists them, so that a trim can drop them and `memd` is told what the cache holds)
                    self.note_resident(node, a, a + n);
                }
            }
        }
        if let Some(e) = self.files.get_mut(&node) {
            e.pages = e.pages.max(pages_for(size));
        }
        self.stats.writebacks += back.cleaned;
        Ok((back, left))
    }

    /// Put the pages `first..end` of `node` on the table (the kernel holds them, clean).
    fn note_resident(&mut self, node: NodeId, first: u64, end: u64) {
        let Some(e) = self.files.get_mut(&node) else {
            return;
        };
        for q in first..end {
            self.tick += 1;
            let list = lru_pick(&self.writable, &mut self.ro_lru, &mut self.lru, node);
            if let Some(old) = e.held.insert(q, self.tick) {
                list.remove(&old);
            } else {
                self.resident += 1;
            }
            list.insert(self.tick, (node, q));
        }
    }

    /// Take the pages `first..end` of `node` off the table (they were decommitted).
    fn forget_range(&mut self, node: NodeId, first: u64, end: u64) {
        let Some(e) = self.files.get_mut(&node) else {
            return;
        };
        let gone: Vec<u64> = e.held.range(first..end).map(|(&pg, _)| pg).collect();
        for q in gone {
            if let Some(stamp) = e.held.remove(&q) {
                lru_pick(&self.writable, &mut self.ro_lru, &mut self.lru, node).remove(&stamp);
                self.resident -= 1;
            }
        }
    }

    /// `Fs::set_size` through the cache (a `SetSize` of the protocol, a truncating open): the caller has written the file's dirty pages back, so a cut loses nothing the disk should have. The file system
    /// sets the size and the VMO's content size follows (the kernel drops the pages past a cut, ends reads past it, and a growth is a hole of zeros); the pages from the one that held the old end are dropped
    /// so that what is supplied again is zero past the new end.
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
        let old = fs.size(node).map_err(OpError::Fs)?;
        fs.set_size(node, size).map_err(OpError::Fs)?;
        if let Some(e) = self.files.get_mut(&node) {
            e.pages = pages_for(size);
        }
        p.set_content_size(node, size).map_err(OpError::Pager)?;
        let from = size.min(old) / PAGE;
        let last = pages_for(size.max(old));
        if last > from {
            let _ = p.decommit(node, from, last - from);
            self.forget_range(node, from, last);
        }
        Ok(())
    }
}

/// The most pages one writeback transaction writes: a grant's run (STR10).
pub const MAX_RUN_PAGES: u64 = crate::MAX_RUN_PAGES;

/// What one [`Cache::write_back`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Back {
    /// The kernel's size and time of the file when the pages were listed.
    pub size: u64,
    pub modified_ns: u64,
    /// Bytes written to the file, and pages made clean.
    pub bytes: u64,
    pub cleaned: u64,
    /// Clean pages a writer still paid for, dropped.
    pub unpaid: u64,
    /// Transactions made (0 or 1).
    pub transactions: u64,
}
