//! The disk filesystem server (FS-SPEC section 5, step 5c): speaks the file protocol over channels, one connection per open
//! node, on top of the pure `doofs` crate and one block driver (`rt::blk::BlkDevice`, a ring). It mounts the volume at start (the
//! newest superblock slot that verifies; the free map is rebuilt by the walk), serves, and commits every few seconds, on
//! `Sync` and when its last client has gone. Single-threaded: one port, every connection bound. The file protocol's
//! request handling is `fileserver`'s (STR8), shared with `memfsd`; this file is the disk backend.
//!
//! **The page cache (T316).** `fsd` is the pager (`pager_create`) of one VMO per file that has been given out with `GetVmo`: a client maps
//! it and reads the file's pages, `fsd` supplies each page from the file's blocks when it is first touched, and drops the pages a `Write` or a
//! `SetSize` changes. The cache has no cap and no count of files of its own (IOL3, OD410; Linux's page cache: the creator pays, OD212): the pages are
//! charged to `fsd`'s job, so the job's limit, `memd`'s trims and the kernel's reclaim of clean pager pages bound it, and a supply the job refuses drops
//! the oldest clean pages and is tried once more. (`CACHE_PAGES=<n>` in the startup environment is a test setting: a cap.) The logic is `doofs::cache`;
//! this file is the kernel half (`Kernel`) and the wiring. `fsd` never touches a page of its own VMOs that may be absent (it would wait for itself): it reads a
//! file's bytes from `doofs` and supplies copies.
//!
//! **Writeback (T317).** A connection that may write gets a VMO handle that may write, so a client can map a file shared and store to it. The
//! kernel tracks which pages were stored to (they are *dirty*: it never drops one) and tells `fsd` with a request of kind WRITEBACK, which starts
//! the commit interval. `fsd` writes the dirty pages to the file system (`Cache::writeback`: begin, read, `Fs::write`, done) on the commit
//! interval, on `Sync` (which is what `fsync` and `msync(MS_SYNC)` send), before a `Read` of a file that has a VMO (so a read sees what a mapping
//! stored), before a `Write` or a `SetSize` of one, when the cache is over a test cap, and before the last commit. Only the files that **may** be dirty
//! are looked at (a notice names one, a client's read of a writable file and the server's own write note one; a full channel's worth of requests read
//! at once sets a sweep of every writable file, for a notice a full channel lost). A file's VMO is RESIZABLE and follows
//! the file's length (OD248).
//!
//! **Data held by the client (SIO4, OD383).** `DataVmo` gives an open file description the file's VMO (without MAP) and a page that says how long the
//! file is (`proto::file::FileState`): the client reads and writes inside the size by itself. `fsd` publishes a cut before it changes the pages and a
//! growth after. It counts the connections that hold a file's data; when the last has closed, and no mapper was ever given the VMO, the dirty pages
//! are written and the VMO is let go.
//!
//! **A cache miss does not block the loop (SIO3; `doofs::bcache`).** `fsd` keeps a cache of the volume's blocks. A request (a
//! client's, or the pager's) that needs a block that is not there starts the read, is set aside, and is run again from the start
//! when the block is here; meanwhile every other connection is served. Its connection is not read (`Core::park`), so a client has
//! one request under way. What would not bear a second run waits for the disk instead (`Device::commit_point`): a change once it
//! is kept, a writeback, a commit, a `GetVmo`. A sequential `Read` starts the reading of what follows. The reads left
//! outstanding go by the ring and lend the driver no priority; what waits is a call and does. The block cache is 0.8% of the machine's RAM (at least
//! 512 blocks: `CACHE_BLOCKS=<n>` is a test setting) and is trimmed when `memd` says memory is short.
#![no_std]
#![no_main]

/// Say why the server is ending (unless the parent asked for quiet): a volume server that exits is otherwise silent.
static QUIET: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
macro_rules! why {
    ($code:expr, $what:expr) => {{
        if !QUIET.load(core::sync::atomic::Ordering::Relaxed) {
            rt::println!("fsd: exit {}: {}", $code, $what);
        }
        return $code;
    }};
}

extern crate alloc;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use doofs::bcache::{CachedDevice, Disk, Sink, Suspended, Wait};
use doofs::cache::{Cache, OpError, PagerError, Pages, PAGE};
use doofs::{AttrType, Fs, FsError, NodeId, Term, ROOT};
use falloc::OrAbort;
use fileserver::Backend as FileBackend;
use fileserver::Lent;
use fsfmt::{DevError, Device, BLOCK};
use memfs::{Error, Kind};
use proto::file::{self, op, rights as pr, status, FileState};
use proto::startup::Role;
use rt::abi::rights::{Rights, VmoRights};
use rt::abi::status::Status;
use rt::blk::BlkDevice;
use rt::pipeline::{Backend, Event};
use rt::ring::DOORBELL;
use rt::service::{self, Core, Req, Sent, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::Limits as Limits2;

/// The server's total pool (R-SPEC.md, OD84): none of its own in any field (QDEF2, OD409). What the server keeps for a client is charged to the
/// client's account as held bytes and admitted only if the heap can grow (`NO_MEMORY` otherwise).
const POOL: Limits2 = Limits2::NONE;
// The page cache has no cap of its own and the files that have a VMO no count (IOL3): the pages are charged to `fsd`'s job (OD212), which, `memd` and
// the kernel bound. A VMO that was given out to be mapped (`GetVmo`) lives as long as `fsd` does: the kernel tells `fsd`
// nothing when the last holder of a VMO lets go, and a pager that has closed its handle cannot answer for the pages (a waiter would wait for ever).
// One given out as data alone (`DataVmo`: the handle has no MAP) goes with the last connection that holds it, unless a holder has made a child of
// it (READ is enough for that, and a private child can be mapped): then it stays until the child is gone. A holder that kept its handle past that and
// touches a page afterwards is not answered (Q-LETGO).
/// The key `fsd` binds its pager's request channel on the port with (the top bit: the runtime's keys count up from 1).
const PAGER_KEY: u64 = 1 << 63;
/// The key of the clock service's channel (a back end of the loop).
const CLOCK_KEY: u64 = 1 << 63 | 1;
/// The block driver has completed a read (its ring's event); it has gone (its channel).
const BLK_KEY: u64 = 1 << 63 | 2;
const BLK_GONE_KEY: u64 = 1 << 63 | 3;
/// The blocks of the volume `fsd` caches at least (2 MiB). The usual figure is `ram_pages / CACHE_BLOCKS_RAM_DIV` (0.8% of RAM: 2048 blocks on 1 GiB,
/// 16384 on 8 GiB), unless the startup environment says `CACHE_BLOCKS=<n>`.
const CACHE_BLOCKS: usize = 512;
const CACHE_BLOCKS_RAM_DIV: u64 = 128;
// (the cache's copies of the kernel's codes, which `doofs` cannot take from `abi`)
const _: () = {
    assert!(doofs::cache::QUOTA == Status::Quota as i32);
    assert!(doofs::cache::NO_MEMORY == Status::NoMemory as i32);
};
/// The pager's requests read in one drain that mean the channel was full (the kernel keeps room for 128, `EXC_QUEUE_MSGS`, SYSCALLS `pager_create`): a
/// notice may have been lost to it.
const FULL_CHANNEL: u32 = 128;
/// A sequential `Read` starts the reading of this many blocks ahead, again when less than half of them are left.
const AHEAD_BLOCKS: u64 = 32;
/// The pages the page cache supplies ahead of a file read in order.
const AHEAD_PAGES: u64 = 16;
/// The rights of the File `GetVmo` gives a read-only connection: read and map the file's pages, pass the handle on. A File never has COMMIT or RESIZE (STR20).
const FILE_VMO_RIGHTS: u32 = Rights::READ.0
    | VmoRights::MAP.bits()
    | Rights::DUPLICATE.0
    | Rights::TRANSFER.0
    | Rights::INSPECT.0; // (the VMO's size, which a mapper reads: `object_get_info`'s VMO topic, AC5)
/// The rights of the handle `GetVmo` gives a connection that may write: also WRITE, so a client may map the file shared and writable (T317: the
/// kernel tracks the stores and `fsd` writes the pages back).
const FILE_VMO_RIGHTS_RW: u32 = FILE_VMO_RIGHTS | Rights::WRITE.0;

/// The block ring as `doofs::bcache`'s disk.
struct BlkDisk(BlkDevice);

impl Disk for BlkDisk {
    fn blocks(&self) -> u64 {
        Device::blocks(&self.0)
    }
    fn read(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> Result<(), DevError> {
        Device::read(&mut self.0, addr, buf)
    }
    fn start_read(&mut self, addr: u64, count: usize) -> Result<bool, DevError> {
        self.0.start_read(addr, count as u32)
    }
    fn completion(&mut self, block: &mut Sink<'_>) -> bool {
        self.0.completion(false, block)
    }
    fn write(&mut self, addr: u64, data: &[u8; BLOCK]) -> Result<(), DevError> {
        Device::write(&mut self.0, addr, data)
    }
    fn flush(&mut self) -> Result<(), DevError> {
        Device::flush(&mut self.0)
    }
}

/// What waits for a block, to be run again.
enum Work {
    /// A client's request, which the file protocol's handler (`fileserver`) keeps under `token`.
    Request(fileserver::Token),
    /// The pager's: `count` pages of `node` from `page`.
    Page { node: NodeId, page: u64, count: u64 },
}

/// The kernel half of the page cache: the pager and the VMOs of the files that have one (the server's own handles).
struct Kernel {
    /// The pager (0 until the first `GetVmo`) and the user end of its request channel.
    pager: u64,
    requests: u64,
    vmos: alloc::collections::BTreeMap<NodeId, u64>,
}

/// A kernel call's answer: the result, or the pager error of its status. Nothing is called again: what has to be waited for, the kernel waits for before it answers
/// (OD419).
fn kcall(r: rt::Ret) -> Result<rt::Ret, PagerError> {
    if r.status == 0 {
        Ok(r)
    } else {
        Err(PagerError(r.status))
    }
}

impl Pages for Kernel {
    fn create(&mut self, node: NodeId, pages: u64) -> Result<(), PagerError> {
        let r = kcall(sys::pager_create_vmo(
            self.pager,
            node,
            pages * PAGE,
            rt::abi::vmo_flags::RESIZABLE,
        ))?;
        self.vmos.insert(node, r.a1 as u64);
        Ok(())
    }

    fn resize(&mut self, node: NodeId, pages: u64) -> Result<(), PagerError> {
        let vmo = *self
            .vmos
            .get(&node)
            .ok_or(PagerError(Status::BadHandle.code()))?;
        kcall(sys::vmo_set_size(vmo, pages * PAGE)).map(|_| ())
    }

    fn supply(&mut self, node: NodeId, page: u64, data: &[u8]) -> Result<(), PagerError> {
        let vmo = *self
            .vmos
            .get(&node)
            .ok_or(PagerError(Status::BadHandle.code()))?;
        // the run of pages moves from an anonymous VMO of ours (nothing maps it): one VMO, one write and one supply for it
        let len = data.len() as u64;
        let src = kcall(sys::vmo_create(len / PAGE))?.a1 as u64;
        let r = kcall(sys::vmo_write(src, 0, data.as_ptr(), data.len()))
            .and_then(|_| kcall(sys::pager_supply(self.pager, vmo, page * PAGE, len, src, 0)));
        sys::handle_close(src);
        r.map(|_| ())
    }

    fn fail(&mut self, node: NodeId, page: u64, status: i32) {
        if let Some(&vmo) = self.vmos.get(&node) {
            // (a status the kernel does not take for a failure is a failure of the I/O)
            let st = if status < 0 && status != Status::ShouldWait.code() {
                status
            } else {
                status::IO_ERROR
            };
            let _ = sys::pager_fail(self.pager, vmo, page * PAGE, PAGE, st);
        }
    }

    fn decommit(&mut self, node: NodeId, page: u64, count: u64) -> Result<(), PagerError> {
        let vmo = *self
            .vmos
            .get(&node)
            .ok_or(PagerError(Status::BadHandle.code()))?;
        kcall(sys::vmo_decommit(vmo, page * PAGE, count * PAGE)).map(|_| ())
    }

    fn dirty_runs(
        &mut self,
        node: NodeId,
        page: u64,
        count: u64,
    ) -> Result<Vec<(u64, u64)>, PagerError> {
        let vmo = *self
            .vmos
            .get(&node)
            .ok_or(PagerError(Status::BadHandle.code()))?;
        let mut runs: Vec<(u64, u64)> = Vec::new();
        let (mut at, end) = (page, page + count);
        // (the kernel takes at most `MAX_PAGER_RANGE_PAGES` a call, KW1: the window in pieces, and a run that crosses a piece's end is joined again)
        let most = rt::abi::limits::MAX_PAGER_RANGE_PAGES;
        while at < end {
            let piece_end = end.min(at + most);
            // (the kernel lists at most this many runs a call: ask again after the last one if there are more)
            let mut words = [0u64; 2 * 256];
            let r = kcall({
                sys::pager_query_dirty(
                    self.pager,
                    vmo,
                    at * PAGE,
                    (piece_end - at) * PAGE,
                    words.as_mut_ptr().cast(),
                    256,
                )
            })?;
            let (got, avail) = (r.a1, r.a2);
            for i in 0..got.min(256) {
                let (first, pages) = (words[2 * i] / PAGE, words[2 * i + 1] / PAGE);
                match runs.last_mut() {
                    Some((f, n)) if *f + *n == first => *n += pages,
                    _ => runs.push((first, pages)),
                }
            }
            if avail > got && got > 0 {
                // (more runs in this piece: from the end of the last one)
                let Some(&(a, n)) = runs.last() else { break };
                at = a + n;
            } else {
                at = piece_end;
            }
        }
        Ok(runs)
    }

    fn writeback_begin(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        let vmo = *self
            .vmos
            .get(&node)
            .ok_or(PagerError(Status::BadHandle.code()))?;
        // (in pieces of at most `MAX_PAGER_RANGE_PAGES`, KW1: each piece's pages are in transit and protected together)
        let most = rt::abi::limits::MAX_PAGER_RANGE_PAGES;
        let (mut at, end, mut moved) = (page, page + count, 0u64);
        while at < end {
            let n = (end - at).min(most);
            moved += kcall(sys::pager_writeback_begin(
                self.pager,
                vmo,
                at * PAGE,
                n * PAGE,
            ))?
            .a1 as u64;
            at += n;
        }
        Ok(moved)
    }

    fn writeback_done(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        let vmo = *self
            .vmos
            .get(&node)
            .ok_or(PagerError(Status::BadHandle.code()))?;
        let most = rt::abi::limits::MAX_PAGER_RANGE_PAGES;
        let (mut at, end, mut clean) = (page, page + count, 0u64);
        while at < end {
            let n = (end - at).min(most);
            clean += kcall(sys::pager_writeback_done(
                self.pager,
                vmo,
                at * PAGE,
                n * PAGE,
            ))?
            .a1 as u64;
            at += n;
        }
        Ok(clean)
    }

    fn read_page(&mut self, node: NodeId, page: u64) -> Result<Vec<u8>, PagerError> {
        let vmo = *self
            .vmos
            .get(&node)
            .ok_or(PagerError(Status::BadHandle.code()))?;
        // (QDEF0: a heap that cannot hold the page refuses with NO_MEMORY, and the pager lives)
        let mut buf = Vec::new();
        if buf.try_reserve_exact(PAGE as usize).is_err() {
            return Err(PagerError(Status::NoMemory.code()));
        }
        buf.resize(PAGE as usize, 0);
        // (a page that is dirty or in transit: the kernel keeps it, so this never waits for the pager)
        kcall(sys::vmo_read(vmo, page * PAGE, buf.as_mut_ptr(), buf.len()))?;
        Ok(buf)
    }

    fn write_bytes(&mut self, node: NodeId, offset: u64, data: &[u8]) -> Result<(), PagerError> {
        let vmo = *self
            .vmos
            .get(&node)
            .ok_or(PagerError(Status::BadHandle.code()))?;
        kcall(sys::vmo_write(vmo, offset, data.as_ptr(), data.len())).map(|_| ())
    }
}

/// The status of a refused write or truncate: the file system's, or the kernel's own (a page it would not drop).
fn op_status(e: OpError) -> i32 {
    match e {
        OpError::Fs(e) => fstat(e, 0),
        OpError::Pager(error) => error.0,
    }
}

/// A reply the client has no room for is kept this long (ticks) before the connection is dropped.
const HOLD_TIMEOUT: u64 = 30_000;

/// What a connection keeps for `fsd` besides the file protocol's own (`fileserver::Conn`).
#[derive(Clone, Copy)]
struct Ext {
    /// A listener channel the registry forwards opens of the published volume to (not a client connection).
    listener: bool,
    /// The connection to `memd` (T322): its notices ask for a trim, its replies are not looked at.
    memd: bool,
    /// This connection holds the file's data (`DataVmo`).
    data: bool,
    /// Where a sequential `Read` would go on, and the block up to which the reading ahead of it has been started.
    next: u64,
    ahead: u64,
}

impl Ext {
    /// A client's connection.
    const FILE: Ext = Ext {
        listener: false,
        memd: false,
        data: false,
        next: 0,
        ahead: 0,
    };
}

type FConn = fileserver::Conn<NodeId, Ext>;

/// What `fsd` keeps of a file whose data a client holds or has held (SIO4).
struct Shared {
    /// The connections that hold the data.
    holders: u32,
    /// The state page: its VMO, and where it is mapped here.
    vmo: u64,
    base: u64,
}

impl Shared {
    fn word(&self) -> &AtomicU64 {
        // SAFETY: `base` is this process's writable mapping of the one page of `vmo`, made by `Volume::state_page` and removed only by
        // `Volume::evict`, which drops the `Shared` with it.
        unsafe { &*(self.base as *const AtomicU64) }
    }

    fn state(&self) -> FileState {
        FileState(self.word().load(Ordering::Relaxed))
    }

    fn set(&self, s: FileState) {
        self.word().store(s.0, Ordering::Release);
    }
}

/// What `fsd` knows of `memd`: the connection's key and what it last reported.
struct Memd {
    key: u64,
    reported: usize,
    last_report: u64,
    txid: u32,
}

/// The volume and everything `fsd` keeps for it, behind the file protocol's handler (`fileserver`).
struct Volume {
    fs: Fs<CachedDevice<BlkDisk>>,
    /// The port of the loop (the pager's request channel is watched on it).
    port: u64,
    /// The requests that wait for a block.
    suspended: Suspended<Work>,
    /// The page cache (T316) and the kernel calls behind it.
    cache: Cache,
    kernel: Kernel,
    /// The files with a state page, and those whose VMO was given out to be mapped (it stays for good).
    shared: BTreeMap<NodeId, Shared>,
    mapped: BTreeSet<NodeId>,
    /// Requests read off the pager's channel since a read found it empty: a full channel's worth means a notice may have been lost (`FULL_CHANNEL`).
    pager_streak: u32,
    /// Files nobody holds whose VMO could not be let go (a child of it, a dirty page, a writeback that failed): tried again at the next `sync`.
    stuck: BTreeSet<NodeId>,
    /// The tick of the first change not yet committed (`None`: nothing to commit).
    dirty_since: Option<u64>,
    /// What a forwarded open is connected to, and the most rights it may have (`ro` and `sub=` of the mount table).
    base: NodeId,
    allowed: u32,
    /// The wall clock (`/svc/clock`), if the volume manager gave a view of it: file times are the service's time, kept as an
    /// offset to the monotonic clock and re-read every `WALL_RESYNC` ticks. Without it they are nanoseconds since boot.
    /// One request outstanding at most; its token is the tick it was sent at.
    clock: Option<Backend<u64>>,
    wall_offset: u64,
    next_wall_sync: u64,
    /// The memory policy (T322): a pager that registered with `memd` trims its cache when asked.
    memd: Option<Memd>,
}

/// Tell `memd` what the cache holds at most this often (ticks), when it changed.
const REPORT_INTERVAL: u64 = 100;

/// Re-read the wall clock this often (ticks).
const WALL_RESYNC: u64 = 30_000;

/// Commit this long (ticks) after the first uncommitted change.
const COMMIT_INTERVAL: u64 = 2_000;

fn err_status(e: Error, name_len: usize) -> i32 {
    match e {
        Error::NotFound => status::NOT_FOUND,
        Error::Exists => status::EXISTS,
        Error::NotEmpty => status::NOT_EMPTY,
        Error::IsDirectory => status::IS_DIRECTORY,
        Error::NotDirectory => status::NOT_DIRECTORY,
        Error::Quota => status::QUOTA,
        // the heap's (or the job's) refusal of memory, not a figure of `Limits` (OD409 (7)): the C library says `ENOMEM`
        Error::NoMemory => Status::NoMemory.code(),
        Error::TooBig => Status::TooBig.code(),
        Error::ReadOnly => Status::AccessDenied.code(),
        Error::BadName if name_len > file::MAX_COMPONENT => status::NAME_TOO_LONG,
        Error::BadEncoding => status::BAD_NAME,
        Error::BadName | Error::BadRange | Error::Invalid => status::BAD_REQUEST,
        // (attributes, indexes, queries and symlinks arrive with the server step; the statuses are defined, nothing sends them yet)
        Error::NoAttr => status::NO_ATTR,
        Error::NoIndex => status::NO_INDEX,
        Error::BadValue => status::BAD_VALUE,
        Error::BadTarget => status::BAD_TARGET,
        // (a shrink under a mapping: only memfsd's VMO store can say it)
        Error::Busy => Status::BadState.code(),
    }
}

/// The status for a failure of any kind: the filesystem's own errors as `memfsd` reports them, a full volume as `NO_SPACE`, a
/// failed or damaged disk as `IO_ERROR`.
fn fstat(e: FsError, name_len: usize) -> i32 {
    match e {
        FsError::Fs(Error::Quota) => status::NO_SPACE, // the volume-wide caps (nodes, metadata, bytes): the volume is full
        FsError::Fs(e) => err_status(e, name_len),
        FsError::NoSpace => status::NO_SPACE,
        FsError::Corrupt | FsError::Io => status::IO_ERROR,
    }
}

fn kind_of(k: Kind) -> fileserver::Kind {
    match k {
        Kind::Dir => fileserver::Kind::Dir,
        Kind::Symlink => fileserver::Kind::Symlink,
        _ => fileserver::Kind::File,
    }
}

fn no_memory(_: falloc::NoMemory) -> i32 {
    Status::NoMemory.code()
}

/// The file protocol's server: the handler, over the volume.
struct Fsd {
    srv: fileserver::Server<Volume, Core<FConn>>,
}

impl Service for Fsd {
    type Conn = FConn;

    fn core(&mut self) -> &mut Core<FConn> {
        &mut self.srv.link
    }

    fn request(&mut self, rq: Req, msg: &[u8], handles: &[u64]) {
        let key = rq.key;
        let ext = self.srv.link.conn(key).map(|c| c.ext);
        if ext.is_some_and(|e| e.memd) {
            for &h in handles {
                sys::handle_close(h);
            }
            if self.srv.backend.memd_message(msg) {
                self.report_to_memd(true);
            }
            return;
        }
        if ext.is_some_and(|e| e.listener) {
            return self.forwarded_open(msg, handles);
        }
        // (the runtime reads at most one handle: more is a protocol violation it has already ended)
        let rq = fileserver::Req { key, rid: rq.rid };
        self.srv.request(rq, msg, handles.first().copied());
    }

    fn backend(&mut self, _key: u64) {
        let v = &mut self.srv.backend;
        while let Some(e) = v.clock.as_mut().and_then(|c| c.next()) {
            v.time_answered(e);
        }
        if let Some(c) = v.clock.take_if(|c| c.is_dead()) {
            self.srv.link.unwatch_backend(CLOCK_KEY);
            sys::handle_close(c.channel());
        }
    }

    fn closed(&mut self, conn: FConn) {
        self.srv.closed(conn);
    }

    /// The pager's request channel: a page of some file's VMO that nobody has supplied.
    fn other_event(&mut self, key: u64, _observed: u32) {
        let v = &mut self.srv.backend;
        if key == PAGER_KEY {
            v.page_requests();
            // (dirty pages are not dropped: if they hold the cache over its cap, write them back so the next request can drop clean ones)
            if v.cache.over_cap() {
                let _ = v.flush();
                v.cache.trim(&mut v.kernel, None);
            }
        } else if key == BLK_KEY {
            // (take what has come: the requests that waited for it run in `tick`)
            v.fs.device_mut().drain();
        } else if key == BLK_GONE_KEY {
            // every read under way fails, and what waits for one runs again and is told
            v.fs.device_mut().disk_mut().0.driver_gone();
            v.fs.device_mut().drain();
            sys::port_unbind(self.srv.link.port(), BLK_KEY);
            sys::port_unbind(self.srv.link.port(), BLK_GONE_KEY);
        }
    }

    fn next_deadline(&mut self) -> Option<u64> {
        let v = &mut self.srv.backend;
        // (a block taken by a call that waited for the disk has no event left to wake the loop)
        if v.suspended.any_ready(v.fs.device_mut()) {
            return Some(0);
        }
        let commit = v.dirty_since.map(|t| t + COMMIT_INTERVAL);
        let report = v
            .memd
            .as_ref()
            .filter(|m| m.reported != v.cache.resident())
            .map(|m| m.last_report + REPORT_INTERVAL);
        match (commit, report) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn tick(&mut self) {
        self.report_to_memd(false);
        if let Some(t) = self.srv.backend.dirty_since {
            if sys::clock_get() >= t + COMMIT_INTERVAL {
                // (a commit waits for the disk: a reply kept back goes first)
                self.srv.link.flush();
                self.srv.backend.sync_all();
            }
        }
        self.run_ready();
    }
}

impl Fsd {
    /// Run again what waited for a block that is here now.
    fn run_ready(&mut self) {
        // (each turn takes one; a request run `MAX_RESTARTS` times does not come back)
        loop {
            let v = &mut self.srv.backend;
            let Some((wait, work)) = v.suspended.take_ready(v.fs.device_mut()) else {
                break;
            };
            // (running it may wait for the disk: a reply kept back goes first)
            self.srv.link.flush();
            match work {
                Work::Request(token) => self.srv.resume(token),
                Work::Page { node, page, count } => {
                    self.srv.backend.page_in(node, page, count, wait.runs)
                }
            }
        }
    }

    /// Tell `memd` what the cache holds, when it changed and the interval has passed (or at once, `now`).
    fn report_to_memd(&mut self, now: bool) {
        if let Some((key, req)) = self.srv.backend.memd_report(now) {
            let _ = self.srv.link.send(key, req, None);
        }
    }

    /// An open the registry forwarded to a listener: the client's endpoint becomes a connection to the volume's base
    /// directory in an account of its own, with the rights it asked for (never more than the mount allows).
    fn forwarded_open(&mut self, msg: &[u8], hs: &[u64]) {
        let ok = file::decode_request(msg)
            .ok()
            .filter(|r| r.op == op::OPEN && r.payload.is_empty() && hs.len() == 1);
        let Some(req) = ok else {
            for &h in hs {
                sys::handle_close(h);
            }
            return;
        };
        let Ok(account) = self.srv.link.open_account(svc::ROOT, Limits2::NONE) else {
            sys::handle_close(hs[0]);
            return;
        };
        let (base, allowed) = (self.srv.backend.base, self.srv.backend.allowed);
        let rights = req.rights & allowed;
        if self
            .srv
            .add_conn(account, hs[0], base, rights, true, Ext::FILE)
            .is_err()
        {
            sys::handle_close(hs[0]);
            let _ = self.srv.link.accounts().close(account);
        }
    }
}

impl Volume {
    /// Serve `count` pages of `node` for the pager, as a client's request is run (`attempt`).
    fn page_in(&mut self, node: NodeId, page: u64, count: u64, runs: u32) {
        self.fs.device_mut().begin(runs);
        self.cache
            .serve_run(&mut self.kernel, &mut self.fs, node, page, count);
        if let Some(wait) = self.fs.device_mut().end(runs) {
            self.suspended
                .push(self.fs.device_mut(), wait, Work::Page { node, page, count });
        }
    }

    /// After a `Read` of `len` bytes at `offset`: if it goes on from the last, start reading what follows.
    fn read_ahead(&mut self, c: &mut Ext, node: NodeId, offset: u64, len: u64) {
        let sequential = offset == c.next && len > 0;
        c.next = offset.saturating_add(len);
        let at = c.next.div_ceil(BLOCK as u64);
        if !sequential {
            c.ahead = at;
            return;
        }
        if at + AHEAD_BLOCKS / 2 < c.ahead {
            return;
        }
        let from = c.ahead.max(at);
        c.ahead = from + AHEAD_BLOCKS;
        // (a hint: a miss in finding the blocks ends it, and nothing waits)
        self.fs.device_mut().begin(0);
        self.fs.read_ahead(node, from, AHEAD_BLOCKS);
        let _ = self.fs.device_mut().end(0);
    }

    /// A message from `memd`: a notice asks for a trim for a level; anything else (the replies) is not looked at. `true`: the cache was trimmed,
    /// and `memd` is to be told at once what it holds.
    fn memd_message(&mut self, msg: &[u8]) -> bool {
        let reply = proto::memd::decode_reply(msg);
        let Some(level) = reply.as_ref().and_then(proto::memd::notice_level) else {
            // the answer to the registration (txid 1): a refusal means this cache is not a pager, and it stops reporting
            if reply
                .as_ref()
                .is_some_and(|r| r.txid == 1 && r.status != proto::memd::status::OK)
            {
                rt::println!("fsd: memd refused the registration: the cache is not trimmed");
                self.memd = None;
            }
            return false;
        };
        // (dirty pages are written back first: the kernel keeps them, and the cache can only give back clean ones)
        let _ = self.flush();
        // (the block cache is all clean: trimmed to the same share, and never below two runs, so that a request's run still fits)
        let blocks = self.fs.device_mut().resident();
        let block_target = (proto::memd::trim_target(blocks as u64, level) as usize)
            .max(2 * doofs::bcache::MAX_RUN);
        let dropped = self.fs.device_mut().trim_to(block_target);
        let target = proto::memd::trim_target(self.cache.resident() as u64, level) as usize;
        let released = self.cache.trim_to(&mut self.kernel, target);
        rt::println!(
            "fsd: trim level={} released={released} blocks={dropped} held={}",
            if level == proto::memd::Level::Critical {
                "critical"
            } else {
                "low"
            },
            self.cache.resident()
        );
        true
    }

    /// The report to send `memd` (its key, the request), when the cache's size changed and the interval has passed (or at once, `now`).
    fn memd_report(&mut self, now: bool) -> Option<(u64, falloc::FVec<u8>)> {
        let resident = self.cache.resident();
        let t = sys::clock_get();
        let m = self.memd.as_mut()?;
        if m.reported == resident || (!now && t < m.last_report + REPORT_INTERVAL) {
            return None;
        }
        m.txid = m.txid.wrapping_add(1).max(2); // (1 is the registration's)
        let req = proto::memd::encode_request(
            m.txid,
            proto::memd::OP_REPORT,
            &(resident as u64).to_le_bytes(),
        );
        m.reported = resident;
        m.last_report = t;
        // (a report that cannot be built is not sent: the next interval sends the figure again)
        req.ok().map(|req| (m.key, req))
    }

    /// Serve the page requests the kernel has written (a bounded batch per wake-up, so that the connections are not starved).
    fn page_requests(&mut self) {
        for _ in 0..16 {
            let mut b = [0u8; rt::abi::pager::REQUEST_BYTES];
            let r = sys::channel_read(
                self.kernel.requests,
                b.as_mut_ptr(),
                b.len(),
                core::ptr::null_mut(),
                0,
            );
            if r.status != 0 || r.a1 as usize != b.len() {
                // (the channel is empty: the next drain starts a new streak)
                self.pager_streak = 0;
                break;
            }
            let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
            let (node, offset, len, kind) = (w(0), w(1), w(2), w(3));
            self.pager_streak += 1;
            if self.pager_streak >= FULL_CHANNEL {
                // (a channel's worth read at once: the kernel's notices are written once and never queued, so one may have been lost to the full
                // channel: the next commit looks at every writable file, once)
                self.pager_streak = 0;
                self.cache.sweep_all();
                self.changed();
            }
            if kind == rt::abi::pager::READ {
                self.page_in(node, offset / PAGE, len / PAGE, 0);
                if self.cache.is_writable(node) {
                    // (a notice for a store may have been lost to a full channel; the page was read by a mapper that may store: look at the file at the
                    // interval's end)
                    self.cache.note_dirty(node);
                    self.changed();
                }
            } else if kind == rt::abi::pager::WRITEBACK {
                // a store went through a mapping of this file (a hint, sent once): the commit interval starts, and its writeback finds the pages
                self.cache.note_dirty(node);
                self.changed();
            }
        }
    }

    /// The pager, made at the first `GetVmo`: its request channel is watched on the port.
    fn ensure_pager(&mut self) -> Result<(), i32> {
        if self.kernel.pager != 0 {
            return Ok(());
        }
        let r = sys::pager_create();
        if r.status != 0 {
            return Err(r.status);
        }
        let (pager, ch) = (r.a1 as u64, r.a2 as u64);
        let b = sys::port_bind(
            self.port,
            ch,
            rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
            PAGER_KEY,
        );
        if b.status != 0 {
            sys::handle_close(ch);
            sys::handle_close(pager);
            return Err(b.status);
        }
        self.kernel.pager = pager;
        self.kernel.requests = ch;
        Ok(())
    }

    /// The VMO of file `node` of `len` bytes (`fsd`'s own handle), made now if this is the first use. The VMO holds a reference to the node while it
    /// lives, so a file that is unlinked while somebody holds its data keeps its bytes.
    fn file_vmo(&mut self, node: NodeId, len: u64) -> Result<u64, i32> {
        // (what follows is not run twice)
        if !self.fs.device_mut().commit_point() {
            return Err(status::IO_ERROR);
        }
        self.ensure_pager()?;
        if !self.cache.has(node) {
            self.fs.retain(node).map_err(|e| fstat(e, 0))?;
            // (a refusal by the kernel, the job's objects or kernel bytes, answers as it is: QUOTA or NO_MEMORY)
            if let Err(e) = self.cache.open(&mut self.kernel, node, len) {
                let _ = self.fs.release(node);
                return Err(e.0);
            }
        }
        self.kernel
            .vmos
            .get(&node)
            .copied()
            .ok_or(Status::BadState.code())
    }

    /// A handle to `node`'s VMO with `rights`; with WRITE among them the cache looks at its pages at every writeback. `file`: a **File** over the VMO (`GetVmo`, STR20: what a client holds of a file's VMO is a File, and fsd keeps
    /// the VMO); otherwise a duplicate (`DataVmo`, which `rt::direct` reads and writes by handle until STR11 deletes it).
    fn give_vmo(&mut self, node: NodeId, vmo: u64, rights: u32, file: bool) -> Result<u64, i32> {
        if rights & Rights::WRITE.0 != 0 {
            self.cache.set_writable(node);
        }
        let d = if file {
            sys::file_create(vmo, u64::from(rights), 0)
        } else {
            sys::handle_duplicate(vmo, rights)
        };
        if d.status != 0 {
            return Err(d.status);
        }
        Ok(d.a1 as u64)
    }

    /// May a holder of a connection with `conn_rights` store into `node`'s pages? Not into a read-only node, whatever the connection says: a store
    /// would be read by the file's other readers and never reach the disk.
    fn may_store(&mut self, node: NodeId, conn_rights: u32) -> bool {
        conn_rights & pr::WRITE != 0 && !self.fs.is_readonly(node).unwrap_or(true)
    }

    /// `GetVmo`: a handle to the file's VMO that reads and maps (and writes, for a connection that may). The VMO stays as long as `fsd`: a mapping
    /// outlives every connection.
    fn get_vmo_of(&mut self, node: NodeId, len: u64, writable: bool) -> Result<u64, i32> {
        let vmo = self.file_vmo(node, len)?;
        self.mapped.insert(node);
        let rights = if writable {
            FILE_VMO_RIGHTS_RW
        } else {
            FILE_VMO_RIGHTS
        };
        self.give_vmo(node, vmo, rights, true)
    }

    /// `DataVmo` on the connection with state `c`: `which` 0 the file's VMO (never mapped by its holder), 1 the state page. The connection is counted as a
    /// holder of the file's data.
    fn data_vmo_of(
        &mut self,
        c: &mut Ext,
        node: NodeId,
        len: u64,
        conn_rights: u32,
        which: u64,
    ) -> Result<u64, i32> {
        if len > FileState::MAX_SIZE {
            return Err(Status::NotSupported.code());
        }
        let store = self.may_store(node, conn_rights);
        let vmo = self.file_vmo(node, len)?;
        let page = match self.state_page(node, len) {
            Ok(p) => p,
            Err(e) => {
                if !self.mapped.contains(&node) {
                    self.evict(node);
                }
                return Err(e);
            }
        };
        if !c.data {
            c.data = true;
            if let Some(s) = self.shared.get_mut(&node) {
                s.holders += 1;
            }
        }
        match which {
            0 => {
                let mut rights = Rights::DUPLICATE.0 | Rights::TRANSFER.0;
                if conn_rights & pr::READ != 0 {
                    rights |= Rights::READ.0;
                }
                if store {
                    rights |= Rights::WRITE.0;
                }
                self.give_vmo(node, vmo, rights, false)
            }
            _ => {
                let d = sys::handle_duplicate(
                    page,
                    Rights::READ.0 | VmoRights::MAP.bits() | Rights::TRANSFER.0,
                );
                if d.status != 0 {
                    return Err(d.status);
                }
                Ok(d.a1 as u64)
            }
        }
    }

    /// `node`'s state page (its VMO's handle), made now if there is none, saying the file is `len` long.
    fn state_page(&mut self, node: NodeId, len: u64) -> Result<u64, i32> {
        if let Some(s) = self.shared.get(&node) {
            return Ok(s.vmo);
        }
        let v = sys::vmo_create(1);
        if v.status != 0 {
            return Err(v.status);
        }
        let vmo = v.a1 as u64;
        // (a stranger's job maps it, so it is committed now: V1)
        let mut r = sys::vmo_commit(vmo, 0, PAGE);
        let me = sys::process_self();
        if r.status == 0 {
            r = me;
        }
        if r.status == 0 {
            r = sys::process_map_anywhere(me.a1 as u64, vmo, 0, PAGE, 3);
        }
        if me.status == 0 {
            sys::handle_close(me.a1 as u64);
        }
        if r.status != 0 {
            sys::handle_close(vmo);
            return Err(r.status);
        }
        let s = Shared {
            holders: 0,
            vmo,
            base: r.a1 as u64,
        };
        s.set(FileState::new(0, len));
        // (what a client's call may cover: it keeps its calls within what the cache can hold at once)
        // SAFETY: `base` is this process's writable mapping of the one page of `vmo`; the second word is inside it and aligned.
        unsafe { &*((s.base + file::RUN_PAGES_AT) as *const AtomicU64) }
            .store(file::run_pages_for(self.cache.cap()), Ordering::Release);
        self.shared.insert(node, s);
        Ok(vmo)
    }

    /// Before an operation that changes the size of `node`: if the file has a state page, what follows must not be run twice (and waits for the disk
    /// rather than miss). `false`: the request has already missed and is run again.
    fn hold_to_publish(&mut self, node: NodeId) -> bool {
        !self.shared.contains_key(&node) || self.fs.device_mut().commit_point()
    }

    /// The file is about to be cut to `size`: say so before its pages change.
    fn publish_cut(&mut self, node: NodeId, size: u64) {
        if let Some(s) = self.shared.get(&node) {
            if size < s.state().size() {
                s.set(s.state().resized(size));
            }
        }
    }

    /// Say how long the file is now (after its pages were changed).
    fn publish(&mut self, node: NodeId) {
        if let Some(s) = self.shared.get(&node) {
            if let Ok(size) = self.fs.size(node) {
                s.set(s.state().resized(size));
            }
        }
    }

    /// A connection has closed: its hold on the node goes, and on the file's data.
    fn gone(&mut self, c: FConn) {
        let _ = self.fs.release(c.node);
        if c.ext.data {
            if let Some(s) = self.shared.get_mut(&c.node) {
                s.holders -= 1;
                if s.holders == 0 && !self.mapped.contains(&c.node) {
                    self.evict(c.node);
                }
            }
        }
        self.changed();
    }

    /// Nothing holds `node`'s data and nothing was given leave to map it: write its dirty pages, let the VMO and the state page go. It stays in
    /// `stuck`, to be tried again, if the file system would not take a page (unless nobody can read the file again: unlinked) or if something still
    /// hangs on the VMO (`Cache::close`).
    fn evict(&mut self, node: NodeId) {
        if self.cache.has(node) {
            if self.flush_file(node) != 0 {
                if self.fs.links(node) != Ok(0) {
                    self.stuck.insert(node);
                    return;
                }
                self.cache.discard(&mut self.kernel, node);
            }
            if !self.cache.close(&mut self.kernel, node) {
                self.stuck.insert(node);
                return;
            }
            if let Some(vmo) = self.kernel.vmos.remove(&node) {
                sys::handle_close(vmo);
            }
            let _ = self.fs.release(node);
        }
        self.stuck.remove(&node);
        if let Some(s) = self.shared.remove(&node) {
            let me = sys::process_self();
            if me.status == 0 {
                sys::process_unmap_range(me.a1 as u64, s.base, PAGE);
                sys::handle_close(me.a1 as u64);
            }
            sys::handle_close(s.vmo);
        }
    }

    /// The evictions that could not be made, again, for the files still unheld.
    fn retry_evictions(&mut self) {
        for node in core::mem::take(&mut self.stuck) {
            // (no state page: its making failed, and nothing was ever given out)
            let unheld = self.shared.get(&node).is_none_or(|s| s.holders == 0);
            if unheld && !self.mapped.contains(&node) {
                self.evict(node);
            }
        }
    }

    /// Ask the clock service for the time, if it is time to; the answer is an event of the loop (`Service::backend`).
    fn ask_time(&mut self) {
        let now = sys::clock_get();
        if now >= self.next_wall_sync {
            self.next_wall_sync = now + WALL_RESYNC;
            if let Some(c) = self.clock.as_mut() {
                // (refused: the last one is still outstanding, or the service has gone: the old offset stays)
                let _ = c.submit(now, proto::clock::encode_now);
            }
        }
    }

    /// An answer of the clock service: the offset of the wall clock from the monotonic one.
    fn time_answered(&mut self, e: Event<u64>) {
        let Event::Reply {
            token: sent,
            bytes,
            handles,
        } = e
        else {
            return;
        };
        for &h in handles.iter() {
            sys::handle_close(h);
        }
        self.set_offset(sent, &bytes);
    }

    /// The clock service's reply to a request sent at tick `sent`.
    fn set_offset(&mut self, sent: u64, reply: &[u8]) {
        if let Some((_, proto::clock::status::OK, nanos, quality)) =
            proto::clock::decode_reply(reply)
        {
            if quality != proto::clock::quality::UNSET {
                self.wall_offset = nanos.saturating_sub(sent.saturating_mul(1_000_000));
            }
        }
    }

    /// File times: wall time if the clock service gave it, else nanoseconds since boot.
    fn stamp(&mut self) {
        self.ask_time();
        let now = sys::clock_get();
        self.fs.set_time(
            now.saturating_mul(1_000_000)
                .saturating_add(self.wall_offset),
        );
    }

    /// Something may have changed on disk: remember when, so the next commit is due.
    fn changed(&mut self) {
        if self.dirty_since.is_none() {
            self.dirty_since = Some(sys::clock_get());
        }
    }

    /// Write the dirty pages of every file's VMO to the file system (they are not durable until the next commit). The first error's status, 0 if
    /// none: a page the file system would not take stays dirty and is tried again.
    fn flush(&mut self) -> i32 {
        // (what is written back carries the time of the writeback, not of the last request)
        self.stamp();
        match self.cache.writeback_all(&mut self.kernel, &mut self.fs) {
            Ok(0) => 0,
            Ok(_) => {
                self.changed();
                0
            }
            Err(e) => {
                self.changed();
                op_status(e)
            }
        }
    }

    /// `flush` for one file.
    fn flush_file(&mut self, node: NodeId) -> i32 {
        self.stamp();
        match self.cache.writeback(&mut self.kernel, &mut self.fs, node) {
            Ok(0) => 0,
            Ok(_) => {
                self.changed();
                0
            }
            Err(e) => op_status(e),
        }
    }

    /// Make everything so far durable: the pages stored through mappings first, then the commit.
    fn sync_all(&mut self) -> i32 {
        self.retry_evictions();
        let wb = self.flush();
        match self.fs.commit() {
            Ok(()) => {
                // (a writeback that failed leaves its pages dirty: the next interval tries again)
                self.dirty_since = if wb == 0 {
                    None
                } else {
                    Some(sys::clock_get())
                };
                wb
            }
            Err(e) => {
                // try again after the interval, not in a busy loop (review finding 3)
                self.dirty_since = Some(sys::clock_get());
                fstat(e, 0)
            }
        }
    }
}

impl FileBackend for Volume {
    type Node = NodeId;
    type Ext = Ext;
    type Wait = Wait;

    fn begin(&mut self, runs: u32) {
        self.fs.device_mut().begin(runs);
    }

    fn end(&mut self, runs: u32) -> Option<Wait> {
        self.fs.device_mut().end(runs)
    }

    fn park(&mut self, token: fileserver::Token, wait: Wait) {
        self.suspended
            .push(self.fs.device_mut(), wait, Work::Request(token));
    }

    /// After a miss nothing is said and nothing is done twice: the request is run again.
    fn before_reply(&mut self) -> fileserver::Outcome {
        if self.fs.device_mut().commit_point() {
            fileserver::Outcome::Proceed
        } else {
            fileserver::Outcome::Suspend
        }
    }

    fn missed(&mut self) -> bool {
        self.fs.device_mut().missed()
    }

    fn start_request(&mut self, _ext: &Ext) {
        // file times are the time of the change, not of the last open (review finding 9)
        self.stamp();
    }

    fn changed(&mut self, _node: NodeId) {
        Volume::changed(self);
    }

    fn child_ext(&mut self, _parent: &Ext, _account_file_bytes: Option<u32>) -> Result<Ext, i32> {
        // (this server holds no file bytes of an account's: the field is checked against the account's and otherwise ignored)
        Ok(Ext::FILE)
    }

    fn conn_added(&mut self, node: NodeId) {
        let _ = self.fs.retain(node);
        self.stamp();
    }

    fn conn_closed(&mut self, conn: FConn) {
        self.gone(conn);
    }

    fn kind(&mut self, node: NodeId) -> Result<fileserver::Kind, i32> {
        self.fs.kind(node).map(kind_of).map_err(|e| fstat(e, 0))
    }

    fn lookup(&mut self, dir: NodeId, name: &[u8]) -> Result<NodeId, i32> {
        self.fs.lookup(dir, name).map_err(|e| fstat(e, name.len()))
    }

    fn walk(&mut self, root: NodeId, comps: &[&[u8]]) -> Result<NodeId, i32> {
        self.fs.walk(root, comps).map_err(|e| fstat(e, 0))
    }

    fn read_link(&mut self, node: NodeId, out: &mut falloc::FVec<u8>) -> Result<(), i32> {
        let t = self.fs.read_link(node).map_err(|e| fstat(e, 0))?;
        out.try_extend_from_slice(&t).map_err(no_memory)
    }

    fn create_file(&mut self, dir: NodeId, name: &[u8]) -> Result<NodeId, i32> {
        self.fs
            .create_file(dir, name)
            .map_err(|e| fstat(e, name.len()))
    }

    fn mkdir(&mut self, dir: NodeId, name: &[u8]) -> Result<(), i32> {
        self.fs
            .mkdir(dir, name)
            .map(|_| ())
            .map_err(|e| fstat(e, name.len()))
    }

    fn unlink(&mut self, dir: NodeId, name: &[u8]) -> Result<(), i32> {
        self.fs.unlink(dir, name).map_err(|e| fstat(e, name.len()))
    }

    fn rename(
        &mut self,
        root: NodeId,
        from: NodeId,
        from_name: &[u8],
        to: NodeId,
        to_name: &[u8],
        exclusive: bool,
    ) -> Result<(), i32> {
        let r = (|| {
            // a symlink must not end up where its target would climb above this connection's root (T117 8)
            let moved = self.fs.lookup(from, from_name)?;
            if self.fs.kind(moved)? == Kind::Symlink {
                let target = self.fs.read_link(moved)?;
                let depth = self.fs.depth_below(to, root)?;
                file::check_link_target(&target, depth)
                    .map_err(|_| FsError::Fs(Error::BadTarget))?;
            }
            // EXCLUSIVE: the target name must be free (an existing one answers EXISTS and nothing moves)
            if exclusive {
                self.fs.rename_noreplace(from, from_name, to, to_name)
            } else {
                self.fs.rename(from, from_name, to, to_name)
            }
        })();
        r.map_err(|e| fstat(e, to_name.len().max(from_name.len())))
    }

    fn symlink(
        &mut self,
        root: NodeId,
        dir: NodeId,
        name: &[u8],
        target: &[u8],
    ) -> Result<(), i32> {
        self.fs
            .symlink(dir, name, target, root)
            .map(|_| ())
            .map_err(|e| fstat(e, name.len()))
    }

    fn is_readonly(&mut self, node: NodeId) -> bool {
        self.fs.is_readonly(node).unwrap_or(true)
    }

    fn read_dir(
        &mut self,
        dir: NodeId,
        cookie: Option<&[u8]>,
        max: usize,
        visit: &mut dyn FnMut(&[u8], fileserver::Kind, u64) -> bool,
    ) -> Result<(), i32> {
        let list = self
            .fs
            .read_dir_ids(dir, cookie, max)
            .map_err(|e| fstat(e, 0))?;
        for (name, k, id) in &list {
            if !visit(name, kind_of(*k), *id + 1) {
                break;
            }
        }
        Ok(())
    }

    /// What `STAT` says about `id`: the kind, size, time and the advisory POSIX attributes (USER-VIEW-SPEC section 6).
    fn stat(&mut self, id: NodeId) -> Result<file::StatInfo, i32> {
        // bytes stored through a data handle or a mapping are in the VMO until written back: the time a `stat` says is theirs too
        if self.cache.is_writable(id) {
            let _ = self.flush_file(id);
        }
        let e = |e| fstat(e, 0);
        let kind = self.fs.kind(id).map_err(e)?;
        let size = self.fs.size(id).map_err(e)?;
        let mtime = self.fs.mtime(id).map_err(e)?;
        let mut get = |name: &[u8]| self.fs.attr_get(id, name).ok().map(|(_, v)| v);
        let mode = file::attr_u32(get(file::ATTR_POSIX_MODE).as_deref());
        let uid = file::attr_u32(get(file::ATTR_POSIX_UID).as_deref());
        let gid = file::attr_u32(get(file::ATTR_POSIX_GID).as_deref());
        Ok(file::StatInfo {
            kind: fileserver::kind_byte(kind_of(kind)),
            size,
            mtime,
            mode,
            uid,
            gid,
            ino: id + 1,
            // (the volume's own id, from its uuid: the same for every client and every boot of it, and not that of any other volume)
            dev: fsfmt::superblock::owner_of(&self.fs.vol.uuid).max(1),
        })
    }

    fn node_id(&mut self, node: NodeId) -> u64 {
        // (one more than the tree's number: the root's is 0, and a file id of 0 means "none" to a client)
        node + 1
    }

    fn size(&mut self, node: NodeId) -> Result<u64, i32> {
        self.fs.size(node).map_err(|e| fstat(e, 0))
    }

    fn set_size(&mut self, node: NodeId, size: u64) -> Result<(), i32> {
        if !self.hold_to_publish(node) {
            // (the attempt has missed: its reply is not sent and it is run again)
            return Err(status::IO_ERROR);
        }
        self.publish_cut(node, size);
        let r = self
            .cache
            .set_size(&mut self.kernel, &mut self.fs, node, size);
        self.publish(node);
        r.map_err(op_status)
    }

    fn read(
        &mut self,
        _ext: &mut Ext,
        node: NodeId,
        offset: u64,
        len: usize,
        out: &mut falloc::FVec<u8>,
    ) -> Result<(), i32> {
        // a mapping of this file may have stored to it: `read` sees those stores (the page cache is the file's newest bytes)
        if self.cache.is_writable(node) {
            let st = self.flush_file(node);
            if st != 0 {
                return Err(st);
            }
        }
        let data = self.fs.read(node, offset, len).map_err(|e| fstat(e, 0))?;
        out.try_extend_from_slice(&data).map_err(no_memory)
    }

    fn after_read(&mut self, ext: &mut Ext, node: NodeId, offset: u64, n: u64) {
        self.read_ahead(ext, node, offset, n);
    }

    fn write(&mut self, node: NodeId, offset: u64, data: &[u8]) -> Result<usize, i32> {
        if !self.hold_to_publish(node) {
            return Err(status::IO_ERROR);
        }
        let r = self
            .cache
            .write(&mut self.kernel, &mut self.fs, node, offset, data);
        self.publish(node);
        r.map_err(op_status)
    }

    fn append(&mut self, node: NodeId, data: &[u8]) -> Result<(u64, usize), i32> {
        if !self.hold_to_publish(node) {
            return Err(status::IO_ERROR);
        }
        let at = self.fs.size(node).map_err(|e| fstat(e, 0))?;
        let r = self
            .cache
            .write(&mut self.kernel, &mut self.fs, node, at, data);
        self.publish(node);
        r.map(|n| (at, n)).map_err(op_status)
    }

    fn sync(&mut self, node: NodeId) -> Result<(), i32> {
        // (waits for the disk, and is not run twice)
        if !self.fs.device_mut().commit_point() {
            return Err(status::IO_ERROR);
        }
        // (the files that may be dirty, and the file the call names)
        self.cache.note_dirty(node);
        match self.sync_all() {
            0 => Ok(()),
            st => Err(st),
        }
    }

    fn get_vmo(&mut self, node: NodeId, conn_rights: u32, _lent: Lent) -> Result<(u64, u64), i32> {
        // A regular file has a VMO (the page cache, T316); a directory or a symlink has no bytes to map.
        let len = match (self.fs.kind(node), self.fs.size(node)) {
            (Ok(Kind::File), Ok(len)) => len,
            (Err(e), _) | (_, Err(e)) => return Err(fstat(e, 0)),
            _ => return Err(status::BAD_REQUEST),
        };
        let store = self.may_store(node, conn_rights);
        self.get_vmo_of(node, len, store).map(|h| (h, len))
    }

    fn data_vmo(
        &mut self,
        ext: &mut Ext,
        node: NodeId,
        conn_rights: u32,
        which: u64,
    ) -> Result<u64, i32> {
        if conn_rights & (pr::READ | pr::WRITE) == 0 {
            return Err(Status::AccessDenied.code());
        }
        if which > 1 {
            return Err(status::BAD_REQUEST);
        }
        let len = match (self.fs.kind(node), self.fs.size(node)) {
            (Ok(Kind::File), Ok(len)) => len,
            (Err(e), _) | (_, Err(e)) => return Err(fstat(e, 0)),
            _ => return Err(status::BAD_REQUEST),
        };
        self.data_vmo_of(ext, node, len, conn_rights, which)
    }

    fn attr_set(&mut self, node: NodeId, ty: u8, name: &[u8], value: &[u8]) -> Result<(), i32> {
        let Some(ty) = AttrType::from_code(ty) else {
            return Err(status::BAD_VALUE);
        };
        Volume::changed(self);
        self.fs
            .attr_set(node, name, ty, value)
            .map_err(|e| fstat(e, name.len()))
    }

    fn attr_get(
        &mut self,
        node: NodeId,
        name: &[u8],
        out: &mut falloc::FVec<u8>,
    ) -> Result<u8, i32> {
        let (ty, v) = self
            .fs
            .attr_get(node, name)
            .map_err(|e| fstat(e, name.len()))?;
        out.try_extend_from_slice(&v).map_err(no_memory)?;
        Ok(ty as u8)
    }

    fn attr_remove(&mut self, node: NodeId, name: &[u8]) -> Result<(), i32> {
        self.fs
            .attr_remove(node, name)
            .map_err(|e| fstat(e, name.len()))
    }

    fn attr_list(
        &mut self,
        node: NodeId,
        after: &[u8],
        visit: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<(), i32> {
        let names = self.fs.attr_list(node).map_err(|e| fstat(e, 0))?;
        for n in names
            .iter()
            .filter(|n| after.is_empty() || n.as_slice() > after)
        {
            if !visit(n) {
                break;
            }
        }
        Ok(())
    }

    fn make_index(&mut self, ty: u8, name: &[u8]) -> Result<(), i32> {
        let Some(ty) = AttrType::from_code(ty) else {
            return Err(status::BAD_VALUE);
        };
        Volume::changed(self);
        self.fs
            .make_index(name, ty)
            .map_err(|e| fstat(e, name.len()))
    }

    fn query(
        &mut self,
        node: NodeId,
        q: &file::Query<'_>,
        emit: &mut dyn FnMut(fileserver::QueryOut<'_>) -> Result<(), i32>,
    ) -> Result<(), i32> {
        let term = match q.term {
            file::QueryTerm::Eq(v) => Term::Eq(v.to_vec()),
            file::QueryTerm::Range { lo, hi } => Term::Range {
                lo: lo.map(<[u8]>::to_vec),
                hi: hi.map(<[u8]>::to_vec),
            },
        };
        let max = usize::try_from(q.max).unwrap_or(usize::MAX);
        let r = self
            .fs
            .query(node, q.index, &term, q.after, max)
            .map_err(|e| fstat(e, 0))?;
        let hits: Vec<file::QueryHit> = r
            .hits
            .iter()
            .map(|h| file::QueryHit {
                key: &h.key,
                id: h.id,
                path: &h.path,
            })
            .collect();
        let resume = r.resume.as_ref().map(|(k, id)| (k.as_slice(), *id));
        emit(fileserver::QueryOut {
            hits: &hits,
            resume,
            more: r.more,
        })
    }
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    QUIET.store(
        env.var(b"QUIET") == Some(&b"1"[..]),
        core::sync::atomic::Ordering::Relaxed,
    );
    let Some(blk_ch) = env.handle(Role::BlockDevice) else {
        why!(3, "no block channel");
    };
    let root_ch = env.handle(Role::ServiceFs);
    // a view of the registry that allows `clock` (the volume manager gives one): the wall clock for file times
    let clock = env.handle(Role::ServiceRegistry).and_then(|h| {
        let mut v = rt::fs::Fs::new(h);
        rt::clock::Clock::connect(&mut v).ok().map(|c| {
            Backend::new(c.into_channel(), 1, proto::clock::REPLY_LEN).or_abort("the clock backend")
        })
    });
    let listeners = [
        env.handle(Role::ServiceListener),
        env.handle(Role::ServiceListenerAlt),
    ];
    if root_ch.is_none() && listeners.iter().all(Option::is_none) {
        why!(3, "nothing to serve on");
    }
    // the mount table's options, as arguments: `ro` and `sub=<dir>`
    let (mut readonly, mut sub): (bool, Option<alloc::vec::Vec<u8>>) = (false, None);
    for a in env.startup.args.iter().skip(1) {
        if a.as_slice() == b"ro" {
            readonly = true;
        } else if let Some(p) = a.strip_prefix(b"sub=") {
            sub = Some(p.to_vec());
        }
    }
    let Some(dev) = BlkDevice::open(blk_ch) else {
        why!(4, "the block device did not answer");
    };
    let cq_event = dev.completion_event();
    let limits = doofs::limits_for_volume(Device::blocks(&dev));
    // (the machine's size, read once: the block cache is 0.8% of its RAM, and at least 2 MiB)
    let Ok(machine) = sys::machine() else {
        why!(8, "the machine's size is not known");
    };
    let cache_blocks = env
        .var(b"CACHE_BLOCKS")
        .and_then(|v| core::str::from_utf8(v).ok())
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| {
            CACHE_BLOCKS.max(
                usize::try_from(machine.ram_pages / CACHE_BLOCKS_RAM_DIV).unwrap_or(usize::MAX),
            )
        });
    let dev = CachedDevice::new(BlkDisk(dev), cache_blocks);
    let vol = match fsfmt::mount(dev) {
        Ok(v) => v,
        // not a doofs volume (or damaged beyond the older slots): fail closed
        Err(e) => why!(5, alloc::format!("mount: {e:?}")),
    };
    let fs = match Fs::open(vol, limits) {
        Ok(f) => f,
        Err(e) => why!(6, alloc::format!("open: {e:?}")),
    };
    let p = sys::port_create();
    if p.status != 0 {
        return 7;
    }
    // (no cap unless the test setting says one)
    let cache_pages = env
        .var(b"CACHE_PAGES")
        .and_then(|v| core::str::from_utf8(v).ok())
        .and_then(|v| v.parse::<usize>().ok());
    let port = p.a1 as u64;
    if sys::port_bind(port, cq_event, DOORBELL, BLK_KEY).status != 0
        || sys::port_bind(port, blk_ch, rt::abi::signals::PEER_CLOSED, BLK_GONE_KEY).status != 0
    {
        return 7;
    }
    let volume = Volume {
        fs,
        port,
        suspended: Suspended::default(),
        // (a cache too small to hold what is read ahead beside what is asked for does not read ahead)
        cache: Cache::new(cache_pages).with_read_ahead(if cache_pages.is_none_or(|n| n >= 64) {
            AHEAD_PAGES
        } else {
            0
        }),
        kernel: Kernel {
            pager: 0,
            requests: 0,
            vmos: BTreeMap::new(),
        },
        shared: BTreeMap::new(),
        mapped: BTreeSet::new(),
        stuck: BTreeSet::new(),
        pager_streak: 0,
        dirty_since: None,
        clock,
        wall_offset: 0,
        next_wall_sync: 0,
        memd: None,
        base: ROOT,
        allowed: if readonly {
            pr::READ | pr::ENUMERATE
        } else {
            pr::ALL
        },
    };
    let core = Core::new(
        port,
        POOL,
        file::MAX_MESSAGE,
        1,
        HOLD_TIMEOUT,
        rt::service::Frame::File,
    );
    let mut server = Fsd {
        srv: fileserver::Server::new(volume, core),
    };
    server.srv.seed_locks(sys::clock_ns());
    // The first time is waited for, by a call (nothing is being served yet, and the first changes are to carry it); later ones are
    // events of the loop.
    let sent = sys::clock_get();
    server.srv.backend.next_wall_sync = sent + WALL_RESYNC;
    // (the clock is optional for a volume: this first call has a deadline of fsd's own, 400 ms, and a service that is not there by then leaves
    // the times since boot until the first resync, which the registry's held open answers when the service is up; nothing here retries)
    let first = server.srv.backend.clock.as_mut().and_then(|c| {
        c.call_until(proto::clock::encode_now, sent + 400)
            .ok()
            .and_then(service::try_copy)
    });
    if let Some(reply) = first {
        server.srv.backend.set_offset(sent, &reply);
    }
    if let Some(ch) = server.srv.backend.clock.as_ref().map(|c| c.channel()) {
        if !server.srv.link.watch_backend(ch, CLOCK_KEY) {
            server.srv.backend.clock = None;
            sys::handle_close(ch);
        }
    }
    if let Some(path) = sub {
        let Ok(comps) = rt::paths::components(&path) else {
            return 10;
        };
        let v = &mut server.srv.backend;
        match v.fs.walk(ROOT, &comps) {
            Ok(id) if v.fs.kind(id) == Ok(Kind::Dir) => v.base = id,
            _ => return 10,
        }
    }
    // The service channel (if any) is a connection to the base directory with every right the mount allows.
    if let Some(ch) = root_ch {
        let (base, allowed) = (server.srv.backend.base, server.srv.backend.allowed);
        if server
            .srv
            .add_conn(svc::ROOT, ch, base, allowed, true, Ext::FILE)
            .is_err()
        {
            return 9;
        }
    }
    for l in listeners.into_iter().flatten() {
        match server.srv.link.add_conn(
            l,
            svc::ROOT,
            FConn::plain(
                ROOT,
                0,
                true,
                Ext {
                    listener: true,
                    ..Ext::FILE
                },
            ),
        ) {
            Some(_) => {}
            None => return 9,
        }
    }
    // The memory policy (T322): a connection to `memd`, if the parent gave one. The cache registers as a pager and is asked to trim when memory is short.
    if let Some(ch) = env.handle(Role::ServiceMemd) {
        let conn = FConn::plain(
            ROOT,
            0,
            true,
            Ext {
                memd: true,
                ..Ext::FILE
            },
        );
        if let Some(key) = server.srv.link.add_conn(ch, svc::ROOT, conn) {
            let req = proto::memd::encode_request(1, proto::memd::OP_PAGER, &0u64.to_le_bytes())
                .or_abort("memd registration");
            if server.srv.link.send(key, req, None) != Sent::Closed {
                server.srv.backend.memd = Some(Memd {
                    key,
                    reported: 0,
                    last_report: sys::clock_get(),
                    txid: 1,
                });
            }
        } else {
            sys::handle_close(ch);
        }
    }
    // mounted and listening: tell the parent (it publishes the volume's names only now)
    if let Some(r) = env.handle(Role::Ready) {
        let _ = sys::channel_write(r, b"r".as_ptr(), 1, core::ptr::null(), 0);
    }
    let code = service::run(&mut server);
    // the last client has gone: leave the volume committed (the pages stored through mappings first)
    let _ = server.srv.backend.sync_all();
    code
}
