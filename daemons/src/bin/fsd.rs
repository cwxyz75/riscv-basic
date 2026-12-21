//! The disk filesystem server (FS-SPEC section 5, step 5c): speaks the file protocol over channels, one connection per open
//! node, on top of the pure `doofs` crate and one block driver (`rt::blk::BlkDevice`, a ring). It mounts the volume at start (the
//! newest superblock slot that verifies; the free map is rebuilt by the walk), serves, and commits every few seconds, on
//! `Sync` and when its last client has gone. Single-threaded: one port, every connection bound. A copy of `memfsd`'s
//! request handling on the other filesystem (work item T114).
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
use doofs::bcache::{CachedDevice, Disk, Sink, Suspended, Wait, MAX_RESTARTS};
use doofs::cache::{Cache, OpError, PagerError, Pages, PAGE};
use doofs::{AttrType, Fs, FsError, NodeId, Term, ROOT};
use falloc::OrAbort;
use fsfmt::{DevError, Device, BLOCK};
use memfs::{Error, Kind};
use proto::file::{self, flags, op, rights as pr, status, FileState};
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
/// The rights of the handle `GetVmo` gives a read-only connection: read and map the file's pages, pass the handle on. Never COMMIT or RESIZE (a
/// pager's handle has RESIZE and the server keeps its own).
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

/// A request that waits for a block, to be run again.
enum Work {
    /// A client's, on connection `rq.key` (parked), with the handle that came with it; its reply is made with `rq`.
    Request {
        rq: Req,
        msg: falloc::FVec<u8>,
        handle: Option<u64>,
    },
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

/// The bytes of a reply (`proto::file` layout), built without aborting on allocation failure.
fn encode_reply(txid: u32, status: i32, a: u64, payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > file::MAX_IO {
        return None;
    }
    let mut v = Vec::new();
    v.try_reserve_exact(file::REPLY_HEADER + payload.len())
        .ok()?;
    v.extend_from_slice(&txid.to_le_bytes());
    v.extend_from_slice(&status.to_le_bytes());
    v.extend_from_slice(&a.to_le_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    Some(v)
}

struct Conn {
    node: NodeId,
    rights: u32,
    is_dir: bool,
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
        // SAFETY: `base` is this process's writable mapping of the one page of `vmo`, made by `Server::state_page` and removed only by
        // `Server::evict`, which drops the `Shared` with it.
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

struct Server {
    fs: Fs<CachedDevice<BlkDisk>>,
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
    core: Core<Conn>,
    /// The tick of the first change not yet committed (`None`: nothing to commit).
    dirty_since: Option<u64>,
    /// What a forwarded open is connected to, and the most rights it may have (`ro` and `sub=` of the mount table).
    base: NodeId,
    allowed: u32,
    /// The wall clock (`/svc/clock`), if the volume manager gave a view of it: file times are the service's time, kept as an
    /// offset to the monotonic clock and re-read every `WALL_RESYNC` ticks. Without it they are nanoseconds since boot.
    /// One request outstanding at most; its token is the tick it was sent at.
    clock: Option<Backend<u64>>,
    /// A walk met a symlink: (components consumed, target text) for the reply (`status::SYMLINK`).
    link_stop: Option<(usize, Vec<u8>)>,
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

fn kind_byte(k: Kind) -> u8 {
    match k {
        Kind::Dir => 2,
        Kind::Symlink => 3,
        _ => 1,
    }
}

impl Service for Server {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn request(&mut self, rq: Req, msg: &[u8], handles: &[u64]) {
        let key = rq.key;
        if self.core.conn(key).is_some_and(|c| c.memd) {
            for &h in handles {
                sys::handle_close(h);
            }
            return self.memd_message(msg);
        }
        if self.core.conn(key).is_some_and(|c| c.listener) {
            return self.forwarded_open(msg, handles);
        }
        // (the runtime reads at most one handle: more is a protocol violation it has already ended)
        let handle = handles.first().copied();
        let Some(wait) = self.attempt(rq, msg, handle, 0) else {
            return;
        };
        match service::try_copy(msg) {
            Some(msg) => {
                self.core.park(key);
                self.suspended.push(wait, Work::Request { rq, msg, handle });
            }
            // (no memory to keep it: it waits for the disk here)
            None => {
                let _ = self.attempt(rq, msg, handle, MAX_RESTARTS);
            }
        }
    }

    fn backend(&mut self, _key: u64) {
        while let Some(e) = self.clock.as_mut().and_then(|c| c.next()) {
            self.time_answered(e);
        }
        if let Some(c) = self.clock.take_if(|c| c.is_dead()) {
            self.core.unwatch_backend(CLOCK_KEY);
            sys::handle_close(c.channel());
        }
    }

    fn closed(&mut self, conn: Conn) {
        self.gone(conn);
    }

    /// The pager's request channel: a page of some file's VMO that nobody has supplied.
    fn other_event(&mut self, key: u64, _observed: u32) {
        if key == PAGER_KEY {
            self.page_requests();
            // (dirty pages are not dropped: if they hold the cache over its cap, write them back so the next request can drop clean ones)
            if self.cache.over_cap() {
                let _ = self.flush();
                self.cache.trim(&mut self.kernel, None);
            }
        } else if key == BLK_KEY {
            // (take what has come: the requests that waited for it run in `tick`)
            self.fs.device_mut().drain();
        } else if key == BLK_GONE_KEY {
            // every read under way fails, and what waits for one runs again and is told
            self.fs.device_mut().disk_mut().0.driver_gone();
            self.fs.device_mut().drain();
            sys::port_unbind(self.core.port(), BLK_KEY);
            sys::port_unbind(self.core.port(), BLK_GONE_KEY);
        }
    }

    fn next_deadline(&mut self) -> Option<u64> {
        // (a block taken by a call that waited for the disk has no event left to wake the loop)
        if self.suspended.any_ready(self.fs.device_mut()) {
            return Some(0);
        }
        let commit = self.dirty_since.map(|t| t + COMMIT_INTERVAL);
        let report = self
            .memd
            .as_ref()
            .filter(|m| m.reported != self.cache.resident())
            .map(|m| m.last_report + REPORT_INTERVAL);
        match (commit, report) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn tick(&mut self) {
        self.report_to_memd(false);
        if let Some(t) = self.dirty_since {
            if sys::clock_get() >= t + COMMIT_INTERVAL {
                // (a commit waits for the disk: a reply kept back goes first)
                self.core.flush();
                self.sync();
            }
        }
        self.run_ready();
    }
}

impl Server {
    /// Run a client's request, `runs` times run before. `Some`: it missed, has said and changed nothing, and is to be run again.
    fn attempt(&mut self, rq: Req, msg: &[u8], handle: Option<u64>, runs: u32) -> Option<Wait> {
        self.link_stop = None;
        self.fs.device_mut().begin(runs);
        self.handle_request(rq, msg, handle);
        self.fs.device_mut().end(runs)
    }

    /// Serve `count` pages of `node` for the pager, as [`Self::attempt`] does a client's request.
    fn page_in(&mut self, node: NodeId, page: u64, count: u64, runs: u32) {
        self.fs.device_mut().begin(runs);
        self.cache
            .serve_run(&mut self.kernel, &mut self.fs, node, page, count);
        if let Some(wait) = self.fs.device_mut().end(runs) {
            self.suspended.push(wait, Work::Page { node, page, count });
        }
    }

    /// Run again what waited for a block that is here now.
    fn run_ready(&mut self) {
        // (each turn takes one; a request run `MAX_RESTARTS` times does not come back)
        while let Some((wait, work)) = self.suspended.take_ready(self.fs.device_mut()) {
            // (running it may wait for the disk: a reply kept back goes first)
            self.core.flush();
            match work {
                Work::Request { rq, msg, handle } => {
                    if !self.core.has_conn(rq.key) {
                        if let Some(h) = handle {
                            sys::handle_close(h);
                        }
                        continue;
                    }
                    match self.attempt(rq, &msg, handle, wait.runs) {
                        Some(wait) => self.suspended.push(wait, Work::Request { rq, msg, handle }),
                        None => self.core.resume(rq.key),
                    }
                }
                Work::Page { node, page, count } => self.page_in(node, page, count, wait.runs),
            }
        }
    }

    /// After a `Read` of `len` bytes at `offset`: if it goes on from the last, start reading what follows.
    fn read_ahead(&mut self, key: u64, offset: u64, len: u64) {
        let Some(c) = self.core.conn_mut(key) else {
            return;
        };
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
        let node = c.node;
        // (a hint: a miss in finding the blocks ends it, and nothing waits)
        self.fs.device_mut().begin(0);
        self.fs.read_ahead(node, from, AHEAD_BLOCKS);
        let _ = self.fs.device_mut().end(0);
    }

    /// A message from `memd`: a notice asks for a trim for a level; anything else (the replies) is not looked at.
    fn memd_message(&mut self, msg: &[u8]) {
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
            return;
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
        self.report_to_memd(true);
    }

    /// Tell `memd` what the cache holds, when it changed and the interval has passed (or at once, `now`).
    fn report_to_memd(&mut self, now: bool) {
        let resident = self.cache.resident();
        let t = sys::clock_get();
        let Some(m) = self.memd.as_mut() else {
            return;
        };
        if m.reported == resident || (!now && t < m.last_report + REPORT_INTERVAL) {
            return;
        }
        m.txid = m.txid.wrapping_add(1).max(2); // (1 is the registration's)
        let req = proto::memd::encode_request(
            m.txid,
            proto::memd::OP_REPORT,
            &(resident as u64).to_le_bytes(),
        );
        m.reported = resident;
        m.last_report = t;
        let key = m.key;
        // (a report that cannot be built is not sent: the next interval sends the figure again)
        if let Ok(req) = req {
            let _ = self.core.send(key, req, None);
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
        let Ok(account) = self.core.open_account(svc::ROOT, Limits2::NONE) else {
            sys::handle_close(hs[0]);
            return;
        };
        let rights = req.rights & self.allowed;
        if self
            .add_conn(account, hs[0], self.base, rights, true)
            .is_err()
        {
            sys::handle_close(hs[0]);
            let _ = self.core.accounts().close(account);
        }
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
            self.core.port(),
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

    /// A handle to `node`'s VMO with `rights`; with WRITE among them the cache looks at its pages at every writeback.
    fn give_vmo(&mut self, node: NodeId, vmo: u64, rights: u32) -> Result<u64, i32> {
        if rights & Rights::WRITE.0 != 0 {
            self.cache.set_writable(node);
        }
        let d = sys::handle_duplicate(vmo, rights);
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
    fn get_vmo(&mut self, node: NodeId, len: u64, writable: bool) -> Result<u64, i32> {
        let vmo = self.file_vmo(node, len)?;
        self.mapped.insert(node);
        let rights = if writable {
            FILE_VMO_RIGHTS_RW
        } else {
            FILE_VMO_RIGHTS
        };
        self.give_vmo(node, vmo, rights)
    }

    /// `DataVmo` on connection `key`: `which` 0 the file's VMO (never mapped by its holder), 1 the state page. The connection is counted as a
    /// holder of the file's data.
    fn data_vmo(
        &mut self,
        key: u64,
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
        if let Some(c) = self.core.conn_mut(key) {
            if !c.data {
                c.data = true;
                if let Some(s) = self.shared.get_mut(&node) {
                    s.holders += 1;
                }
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
                self.give_vmo(node, vmo, rights)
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
    fn gone(&mut self, c: Conn) {
        let _ = self.fs.release(c.node);
        if c.data {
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

    /// Does walking `comps` from `node` meet a symlink? A link in the middle always stops the walk; the last component only if
    /// `follow_last`. If so the stop is remembered for `send_status` and `true` is returned (USER-VIEW-SPEC section 5: a
    /// server never follows a link, the client does).
    fn link_on_path(&mut self, node: NodeId, comps: &[&[u8]], follow_last: bool) -> bool {
        let mut at = node;
        for (i, c) in comps.iter().enumerate() {
            let Ok(id) = self.fs.lookup(at, c) else {
                return false; // missing: the ordinary error follows
            };
            match self.fs.kind(id) {
                Ok(Kind::Symlink) if i + 1 < comps.len() || follow_last => {
                    if let Ok(t) = self.fs.read_link(id) {
                        self.link_stop = Some((i + 1, t));
                        return true;
                    }
                    return false;
                }
                Ok(Kind::Dir) => at = id,
                _ => return false,
            }
        }
        false
    }

    /// A reply that carries only a status, except that `SYMLINK` carries the stop `link_on_path` remembered.
    fn send_status(&mut self, rq: Req, txid: u32, st: i32) {
        if st == status::SYMLINK {
            if let Some((consumed, target)) = self.link_stop.take() {
                return self.send(rq, txid, st, consumed as u64, &target, None);
            }
        }
        self.send(rq, txid, st, 0, &[], None);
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
    fn sync(&mut self) -> i32 {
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

    /// Start serving `ch` as a connection to `node` in `account`. `None` if the runtime refuses
    /// it (not a channel end we may read and write, both ends of one channel, the pool is full): nothing
    /// changes then, and the handle is still the caller's to close.
    fn add_conn(
        &mut self,
        account: svc::AccountId,
        ch: u64,
        node: NodeId,
        rights: u32,
        is_dir: bool,
    ) -> Result<u64, svc::Refuse> {
        // (a connection made is not made again)
        if !self.fs.device_mut().commit_point() {
            return Err(svc::Refuse::Invalid);
        }
        let key = self.core.try_add_conn(
            ch,
            account,
            Conn {
                node,
                rights,
                is_dir,
                listener: false,
                memd: false,
                data: false,
                next: 0,
                ahead: 0,
            },
        )?;
        let _ = self.fs.retain(node);
        self.stamp();
        Ok(key)
    }

    /// End a connection and release what it held.
    fn close_conn(&mut self, key: u64) {
        self.core.close_conn(key);
        self.release_closed();
    }

    fn release_closed(&mut self) {
        while let Some(c) = self.core.pop_closed() {
            self.gone(c);
        }
    }

    /// Send a reply on `key`'s channel; the runtime holds it if the client has no room (backpressure: a
    /// client that never reads stalls itself) and ends the connection if it cannot.
    fn send(
        &mut self,
        rq: Req,
        txid: u32,
        status: i32,
        a: u64,
        payload: &[u8],
        handle: Option<u64>,
    ) {
        // after a miss nothing is said: the request is run again
        if !self.fs.device_mut().commit_point() {
            if let Some(h) = handle {
                sys::handle_close(h);
            }
            return;
        }
        let Some(bytes) = encode_reply(txid, status, a, payload) else {
            // out of memory (or a payload that cannot be a reply): drop the connection
            if let Some(h) = handle {
                sys::handle_close(h);
            }
            self.close_conn(rq.key);
            return;
        };
        if self.core.reply(rq, bytes, handle) == Sent::Closed {
            self.release_closed();
        }
    }

    fn handle_request(&mut self, rq: Req, msg: &[u8], endpoint: Option<u64>) {
        let key = rq.key;
        // file times are the time of the change, not of the last open (review finding 9)
        self.stamp();
        let close_ep = |ep: Option<u64>| {
            if let Some(h) = ep {
                sys::handle_close(h);
            }
        };
        let Ok(req) = file::decode_request(msg) else {
            // (nothing was read; ending a connection is not done twice)
            self.fs.device_mut().commit_point();
            close_ep(endpoint);
            match file::peek_txid(msg) {
                Some(t) => self.send(rq, t, status::BAD_REQUEST, 0, &[], None),
                None => self.close_conn(key),
            }
            return;
        };
        let txid = req.txid;
        let want = op::handles(req.op);
        if want.is_none() || want != Some(usize::from(endpoint.is_some())) {
            close_ep(endpoint);
            self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
            return;
        }
        let (is_dir, conn_rights, node) = {
            let c = self
                .core
                .conn(key)
                .expect("a request came from a live connection");
            (c.is_dir, c.rights, c.node)
        };
        if req.op != op::CLONE
            && req.op != op::ACCOUNT
            && req.op != op::SYNC
            && !matches!(
                req.op,
                op::ATTR_SET | op::ATTR_GET | op::ATTR_REMOVE | op::ATTR_LIST
            )
            && op::is_directory_op(req.op) != is_dir
        {
            close_ep(endpoint);
            let st = if is_dir {
                status::IS_DIRECTORY
            } else {
                status::NOT_DIRECTORY
            };
            self.send(rq, txid, st, 0, &[], None);
            return;
        }
        let need = |r: u32| conn_rights & r == r;
        let denied = Status::AccessDenied.code();
        match req.op {
            op::OPEN | op::CLONE => {
                let path: &[u8] = if req.op == op::OPEN { req.payload } else { &[] };
                if (req.op == op::OPEN && !need(pr::READ)) || req.rights & !conn_rights != 0 {
                    close_ep(endpoint);
                    self.send(rq, txid, denied, 0, &[], None);
                    return;
                }
                let account = self
                    .core
                    .account_of(key)
                    .expect("a live connection has an account");
                let st = self.open(
                    account,
                    node,
                    conn_rights,
                    path,
                    req.flags,
                    req.rights,
                    false,
                    endpoint.unwrap(),
                );
                match st {
                    Ok(kind) => self.send(rq, txid, 0, u64::from(kind), &[], None),
                    Err(s) => {
                        // (the endpoint of a request that will be run again stays)
                        if !self.fs.device_mut().missed() {
                            close_ep(endpoint);
                        }
                        self.send_status(rq, txid, s);
                    }
                }
            }
            op::ACCOUNT => {
                // A clone that is the root of a new account (R-SPEC.md section 3): `a` is the connection
                // limit (low 32 bits) and the in-flight limit (high 32), `b` the bytes held for slow readers. The rights field names the new
                // root's rights, which may not exceed this connection's (refused as a `Clone` is; OD194). They are the connection's
                // nominal rights (the open skips the node's own restrictions, which the data layer enforces whatever a connection
                // says: a root with every right on a read-only node writes nothing there).
                if req.rights & !conn_rights != 0 {
                    close_ep(endpoint);
                    self.send(rq, txid, denied, 0, &[], None);
                    return;
                }
                let Ok(held_bytes) = u32::try_from(req.b) else {
                    close_ep(endpoint);
                    self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                    return;
                };
                // `c`, the file bytes (OD197): this server holds none, so it is checked against the account's and otherwise ignored
                let Some(file_bytes) = proto::file::account_file_bytes(req.payload)
                    .and_then(Limits2::file_bytes_from_wire)
                else {
                    close_ep(endpoint);
                    self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                    return;
                };
                let limits = Limits2 {
                    conns: req.a as u32,
                    held_bytes,
                    inflight: (req.a >> 32) as u32,
                    stream_bytes: u64::MAX,
                    file_bytes,
                };
                let parent = self
                    .core
                    .account_of(key)
                    .expect("a live connection has an account");
                let account = match self.core.open_account(parent, limits) {
                    Ok(a) => a,
                    Err(svc::Refuse::Quota) => {
                        close_ep(endpoint);
                        self.send(rq, txid, status::QUOTA, 0, &[], None);
                        return;
                    }
                    Err(svc::Refuse::NoMemory) => {
                        close_ep(endpoint);
                        self.send(rq, txid, Status::NoMemory.code(), 0, &[], None);
                        return;
                    }
                    Err(_) => {
                        // looser than the connection's own account allows
                        close_ep(endpoint);
                        self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                        return;
                    }
                };
                match self.open(
                    account,
                    node,
                    conn_rights,
                    &[],
                    0,
                    req.rights,
                    true,
                    endpoint.unwrap(),
                ) {
                    Ok(kind) => self.send(rq, txid, 0, u64::from(kind), &[], None),
                    Err(s) => {
                        let _ = self.core.accounts().close(account);
                        if !self.fs.device_mut().missed() {
                            close_ep(endpoint);
                        }
                        self.send_status(rq, txid, s);
                    }
                }
            }
            op::READDIR => {
                if !need(pr::ENUMERATE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let cookie = if req.payload.is_empty() {
                    None
                } else if file::valid_name(req.payload).is_ok() {
                    Some(req.payload)
                } else {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                };
                match self.fs.read_dir(node, cookie, 128) {
                    Ok(list) => {
                        let entries: Vec<file::DirEntry> = list
                            .iter()
                            .map(|(name, k)| file::DirEntry {
                                is_dir: *k == Kind::Dir,
                                is_link: *k == Kind::Symlink,
                                name,
                            })
                            .collect();
                        match file::encode_entries(&entries, file::dir_page(req.b)) {
                            Ok((bytes, n)) => self.send(rq, txid, 0, n as u64, &bytes, None),
                            Err(_) => self.send(rq, txid, Status::NoMemory.code(), 0, &[], None),
                        }
                    }
                    Err(e) => self.send(rq, txid, fstat(e, 0), 0, &[], None),
                }
            }
            op::MKDIR | op::UNLINK => {
                self.changed();
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let r = if req.op == op::MKDIR {
                    self.fs.mkdir(node, req.payload).map(|_| ())
                } else {
                    self.fs.unlink(node, req.payload)
                };
                let st = r.map_or_else(|e| fstat(e, req.payload.len()), |_| 0);
                self.send(rq, txid, st, 0, &[], None);
            }
            op::RENAME => {
                self.changed();
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                // `a` bytes of old path, then the new path (the payload holds nothing else)
                let split = usize::try_from(req.a)
                    .ok()
                    .filter(|n| *n <= req.payload.len());
                let Some(n) = split else {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                };
                let (old, new) = req.payload.split_at(n);
                let (old, new) = match (rt::paths::components(old), rt::paths::components(new)) {
                    (Ok(o), Ok(n)) => (o, n),
                    (Err(e), _) | (_, Err(e)) => return self.send(rq, txid, e, 0, &[], None),
                };
                let (old_last, old_parents) =
                    old.split_last().expect("a split path is never empty");
                let (new_last, new_parents) =
                    new.split_last().expect("a split path is never empty");
                let r = self
                    .fs
                    .walk(node, old_parents)
                    .and_then(|from| Ok((from, self.fs.walk(node, new_parents)?)))
                    .and_then(|(from, to)| {
                        // a symlink must not end up where its target would climb above this connection's root (T117 8)
                        let moved = self.fs.lookup(from, old_last)?;
                        if self.fs.kind(moved)? == Kind::Symlink {
                            let target = self.fs.read_link(moved)?;
                            let depth = self.fs.depth_below(to, node)?;
                            file::check_link_target(&target, depth)
                                .map_err(|_| FsError::Fs(Error::BadTarget))?;
                        }
                        // EXCLUSIVE: the target name must be free (an existing one answers EXISTS and nothing moves)
                        if req.flags & flags::EXCLUSIVE != 0 {
                            self.fs.rename_noreplace(from, old_last, to, new_last)
                        } else {
                            self.fs.rename(from, old_last, to, new_last)
                        }
                    });
                let st = r.map_or_else(|e| fstat(e, new_last.len().max(old_last.len())), |_| 0);
                self.send(rq, txid, st, 0, &[], None);
            }
            op::STAT => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let target = if req.payload.is_empty() {
                    Ok(node)
                } else {
                    match rt::paths::components(req.payload) {
                        Ok(comps) => {
                            if self.link_on_path(node, &comps, req.flags & flags::NOFOLLOW == 0) {
                                return self.send_status(rq, txid, status::SYMLINK);
                            }
                            self.fs.walk(node, &comps)
                        }
                        Err(e) => return self.send(rq, txid, e, 0, &[], None),
                    }
                };
                self.stat_reply(rq, txid, target);
            }
            op::FSTAT => {
                // (a descriptor opened for writing may describe itself, as POSIX `fstat` allows: `tar` does it on its archive)
                if !need(pr::READ) && !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                self.stat_reply(rq, txid, Ok(node));
            }
            op::GETSIZE => {
                // (a writer may learn the size too: `lseek(SEEK_END)` and append need it)
                if !need(pr::READ) && !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                match self.fs.size(node) {
                    Ok(n) => self.send(rq, txid, 0, n, &[], None),
                    Err(e) => self.send(rq, txid, fstat(e, 0), 0, &[], None),
                }
            }
            op::SETSIZE => {
                self.changed();
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                if !self.hold_to_publish(node) {
                    return;
                }
                self.publish_cut(node, req.a);
                let st = self
                    .cache
                    .set_size(&mut self.kernel, &mut self.fs, node, req.a)
                    .map_or_else(op_status, |_| 0);
                self.publish(node);
                self.send(rq, txid, st, 0, &[], None);
            }
            op::READ => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                if req.b as usize > file::MAX_IO {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                }
                let len = req.b as usize;
                // a mapping of this file may have stored to it: `read` sees those stores (the page cache is the file's newest bytes)
                if self.cache.is_writable(node) {
                    let st = self.flush_file(node);
                    if st != 0 {
                        return self.send(rq, txid, st, 0, &[], None);
                    }
                }
                match self.fs.read(node, req.a, len) {
                    Ok(data) => {
                        self.send(rq, txid, 0, data.len() as u64, &data, None);
                        if !self.fs.device_mut().missed() {
                            self.read_ahead(key, req.a, data.len() as u64);
                        }
                    }
                    Err(e) => self.send(rq, txid, fstat(e, 0), 0, &[], None),
                }
            }
            op::WRITE => {
                self.changed();
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                if !self.hold_to_publish(node) {
                    return;
                }
                let r = self
                    .cache
                    .write(&mut self.kernel, &mut self.fs, node, req.a, req.payload);
                self.publish(node);
                match r {
                    Ok(n) => self.send(rq, txid, 0, n as u64, &[], None),
                    Err(e) => self.send(rq, txid, op_status(e), 0, &[], None),
                }
            }
            op::APPEND => {
                self.changed();
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                if !self.hold_to_publish(node) {
                    return;
                }
                let at = match self.fs.size(node) {
                    Ok(n) => n,
                    Err(e) => return self.send(rq, txid, fstat(e, 0), 0, &[], None),
                };
                let r = self
                    .cache
                    .write(&mut self.kernel, &mut self.fs, node, at, req.payload);
                self.publish(node);
                match r {
                    Ok(n) => self.send(rq, txid, 0, n as u64, &at.to_le_bytes(), None),
                    Err(e) => self.send(rq, txid, op_status(e), 0, &[], None),
                }
            }
            op::DATA_VMO => {
                if !need(pr::READ) && !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                if req.a > 1 {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                }
                let len = match (self.fs.kind(node), self.fs.size(node)) {
                    (Ok(Kind::File), Ok(len)) => len,
                    (Err(e), _) | (_, Err(e)) => {
                        return self.send(rq, txid, fstat(e, 0), 0, &[], None)
                    }
                    _ => return self.send(rq, txid, status::BAD_REQUEST, 0, &[], None),
                };
                match self.data_vmo(key, node, len, conn_rights, req.a) {
                    Ok(h) => self.send(rq, txid, 0, 0, &[], Some(h)),
                    Err(st) => self.send(rq, txid, st, 0, &[], None),
                }
            }
            op::ATTR_SET => {
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let Ok((ty, name, value)) = file::decode_attr_set(req.payload) else {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                };
                let Some(ty) = AttrType::from_code(ty) else {
                    return self.send(rq, txid, status::BAD_VALUE, 0, &[], None);
                };
                self.changed();
                let st = self
                    .fs
                    .attr_set(node, name, ty, value)
                    .map_or_else(|e| fstat(e, name.len()), |_| 0);
                self.send(rq, txid, st, 0, &[], None);
            }
            op::ATTR_GET => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                match self.fs.attr_get(node, req.payload) {
                    Ok((ty, v)) => self.send(rq, txid, 0, ty as u64, &v, None),
                    Err(e) => self.send(rq, txid, fstat(e, req.payload.len()), 0, &[], None),
                }
            }
            op::ATTR_REMOVE => {
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                self.changed();
                let st = self
                    .fs
                    .attr_remove(node, req.payload)
                    .map_or_else(|e| fstat(e, req.payload.len()), |_| 0);
                self.send(rq, txid, st, 0, &[], None);
            }
            op::ATTR_LIST => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                match self.fs.attr_list(node) {
                    Ok(names) => {
                        // the names after the cookie (`payload`), as many as fit one reply; `a` says whether more remain
                        let rest: Vec<&[u8]> = names
                            .iter()
                            .map(|n| n.as_slice())
                            .filter(|n| req.payload.is_empty() || *n > req.payload)
                            .collect();
                        match file::encode_names(rest.iter().copied(), file::MAX_IO) {
                            Ok((bytes, n)) => {
                                self.send(rq, txid, 0, u64::from(n < rest.len()), &bytes, None)
                            }
                            Err(_) => self.send(rq, txid, Status::NoMemory.code(), 0, &[], None),
                        }
                    }
                    Err(e) => self.send(rq, txid, fstat(e, 0), 0, &[], None),
                }
            }
            op::MAKE_INDEX => {
                // (the INDEX right is not defined yet, T109(3): writing is what the server asks for)
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let Ok((ty, name)) = file::decode_make_index(req.payload) else {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                };
                let Some(ty) = AttrType::from_code(ty) else {
                    return self.send(rq, txid, status::BAD_VALUE, 0, &[], None);
                };
                self.changed();
                let st = self
                    .fs
                    .make_index(name, ty)
                    .map_or_else(|e| fstat(e, name.len()), |_| 0);
                self.send(rq, txid, st, 0, &[], None);
            }
            op::QUERY => {
                if !need(pr::ENUMERATE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let Ok(q) = file::decode_query(req.a, req.b, req.payload) else {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                };
                let term = match q.term {
                    file::QueryTerm::Eq(v) => Term::Eq(v.to_vec()),
                    file::QueryTerm::Range { lo, hi } => Term::Range {
                        lo: lo.map(<[u8]>::to_vec),
                        hi: hi.map(<[u8]>::to_vec),
                    },
                };
                let max = usize::try_from(q.max).unwrap_or(usize::MAX);
                match self.fs.query(node, q.index, &term, q.after, max) {
                    Ok(r) => {
                        let hits: Vec<file::QueryHit> = r
                            .hits
                            .iter()
                            .map(|h| file::QueryHit {
                                key: &h.key,
                                id: h.id,
                                path: &h.path,
                            })
                            .collect();
                        let cursor = r.resume.as_ref().map(|(k, id)| (k.as_slice(), *id));
                        let Ok((mut bytes, mut n, mut wrote)) =
                            file::encode_hits(&hits, cursor, file::MAX_IO)
                        else {
                            return self.send(rq, txid, Status::NoMemory.code(), 0, &[], None);
                        };
                        if n == 0 && !hits.is_empty() && cursor.is_some() {
                            // (room kept for the resume record must not make a hit that fits alone too big: the last hit is the cursor)
                            let Ok(again) = file::encode_hits(&hits, None, file::MAX_IO) else {
                                return self.send(rq, txid, Status::NoMemory.code(), 0, &[], None);
                            };
                            (bytes, n, wrote) = again;
                        }
                        if n == 0 && !hits.is_empty() {
                            // one hit (a very long path) does not fit a reply: say so instead of `more` forever (T117 11)
                            return self.send(rq, txid, Status::TooBig.code(), 0, &[], None);
                        }
                        let more = r.more || n < hits.len();
                        let mut a = u64::from(more) * file::query_reply::MORE;
                        if wrote {
                            a |= file::query_reply::RESUME;
                        }
                        self.send(rq, txid, 0, a, &bytes, None);
                    }
                    Err(e) => self.send(rq, txid, fstat(e, 0), 0, &[], None),
                }
            }
            op::GETVMO => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                // A regular file has a VMO (the page cache, T316); a directory or a symlink has no bytes to map.
                let len = match (self.fs.kind(node), self.fs.size(node)) {
                    (Ok(Kind::File), Ok(len)) => len,
                    (Err(e), _) | (_, Err(e)) => {
                        return self.send(rq, txid, fstat(e, 0), 0, &[], None)
                    }
                    _ => return self.send(rq, txid, status::BAD_REQUEST, 0, &[], None),
                };
                let store = self.may_store(node, conn_rights);
                match self.get_vmo(node, len, store) {
                    Ok(h) => self.send(rq, txid, 0, 0, &len.to_le_bytes(), Some(h)),
                    Err(st) => self.send(rq, txid, st, 0, &[], None),
                }
            }
            op::SYNC => {
                // (waits for the disk, and is not run twice)
                if !self.fs.device_mut().commit_point() {
                    return;
                }
                // (the files that may be dirty, and the file the call names)
                self.cache.note_dirty(node);
                let st = self.sync();
                self.send(rq, txid, st, 0, &[], None);
            }
            op::SYMLINK => {
                if !need(pr::CREATE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                // `a` bytes of path, then the target
                let split = usize::try_from(req.a)
                    .ok()
                    .filter(|n| *n <= req.payload.len());
                let Some(n) = split else {
                    return self.send(rq, txid, status::BAD_REQUEST, 0, &[], None);
                };
                let (path, target) = req.payload.split_at(n);
                let comps = match rt::paths::components(path) {
                    Ok(c) => c,
                    Err(e) => return self.send(rq, txid, e, 0, &[], None),
                };
                let (last, parents) = comps.split_last().expect("a split path is never empty");
                if self.link_on_path(node, parents, true) {
                    return self.send_status(rq, txid, status::SYMLINK);
                }
                let r = self
                    .fs
                    .walk(node, parents)
                    .and_then(|parent| self.fs.symlink(parent, last, target, node));
                self.changed();
                let st = r.map_or_else(|e| fstat(e, last.len()), |_| 0);
                self.send(rq, txid, st, 0, &[], None);
            }
            op::READLINK => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let comps = match rt::paths::components(req.payload) {
                    Ok(c) => c,
                    Err(e) => return self.send(rq, txid, e, 0, &[], None),
                };
                // (the link itself is the last component: only links in the middle stop the walk)
                if self.link_on_path(node, &comps, false) {
                    return self.send_status(rq, txid, status::SYMLINK);
                }
                match self
                    .fs
                    .walk(node, &comps)
                    .and_then(|id| self.fs.read_link(id))
                {
                    Ok(t) => self.send(rq, txid, 0, t.len() as u64, &t, None),
                    Err(e) => self.send(rq, txid, fstat(e, 0), 0, &[], None),
                }
            }
            _ => {
                close_ep(endpoint);
                self.send(rq, txid, status::BAD_REQUEST, 0, &[], None)
            }
        }
    }

    /// What `STAT` says about `id`: the kind, size, time and the advisory POSIX attributes (USER-VIEW-SPEC section 6).
    fn stat_info(&mut self, id: NodeId) -> Result<file::StatInfo, FsError> {
        let kind = self.fs.kind(id)?;
        let size = self.fs.size(id)?;
        let mtime = self.fs.mtime(id)?;
        let mut get = |name: &[u8]| self.fs.attr_get(id, name).ok().map(|(_, v)| v);
        let mode = file::attr_u32(get(file::ATTR_POSIX_MODE).as_deref());
        let uid = file::attr_u32(get(file::ATTR_POSIX_UID).as_deref());
        let gid = file::attr_u32(get(file::ATTR_POSIX_GID).as_deref());
        Ok(file::StatInfo {
            kind: kind_byte(kind),
            size,
            mtime,
            mode,
            uid,
            gid,
        })
    }

    fn stat_reply(&mut self, rq: Req, txid: u32, target: Result<NodeId, FsError>) {
        // bytes stored through a data handle or a mapping are in the VMO until written back: the time a `stat` says is theirs too
        if let Ok(id) = target {
            if self.cache.is_writable(id) {
                let _ = self.flush_file(id);
            }
        }
        match target.and_then(|id| self.stat_info(id)) {
            Ok(s) => self.send(rq, txid, 0, s.size, &s.to_bytes(), None),
            Err(e) => self.send(rq, txid, fstat(e, 0), 0, &[], None),
        }
    }

    /// Open (or clone, with an empty `path`) a node and bind `endpoint` to it. Returns the kind
    /// byte (1 file, 2 directory) or a status.
    #[allow(clippy::too_many_arguments)]
    fn open(
        &mut self,
        account: svc::AccountId,
        dir: NodeId,
        dir_rights: u32,
        path: &[u8],
        fl: u16,
        want: u32,
        same_rights: bool,
        endpoint: u64,
    ) -> Result<u8, i32> {
        let denied = Status::AccessDenied.code();
        self.changed();
        // The connection limit comes first: nothing may be created or truncated for an open that
        // is going to be refused.
        match self.core.admit(account) {
            Ok(()) => {}
            Err(svc::Refuse::NoMemory) => return Err(Status::NoMemory.code()),
            Err(_) => return Err(status::QUOTA),
        }
        // A clone (or an open of an empty path) names the node it is on: no flag applies.
        let fl = if path.is_empty() { 0 } else { fl };
        let (target, created_new) = if path.is_empty() {
            (dir, false)
        } else {
            let comps = rt::paths::components(path)?;
            let (last, parents) = comps.split_last().expect("a split path is never empty");
            let follow = fl & flags::NOFOLLOW == 0 && fl & flags::EXCLUSIVE == 0;
            if self.link_on_path(dir, &comps, follow) {
                return Err(status::SYMLINK);
            }
            let parent = self.fs.walk(dir, parents).map_err(|e| fstat(e, 0))?;
            match self.fs.lookup(parent, last) {
                Ok(id) => {
                    if fl & flags::CREATE != 0 && fl & flags::EXCLUSIVE != 0 {
                        return Err(status::EXISTS);
                    }
                    (id, false)
                }
                Err(FsError::Fs(Error::NotFound)) if fl & flags::CREATE != 0 => {
                    if dir_rights & pr::CREATE == 0 {
                        return Err(denied);
                    }
                    let id = self
                        .fs
                        .create_file(parent, last)
                        .map_err(|e| fstat(e, last.len()))?;
                    (id, true)
                }
                Err(e) => return Err(fstat(e, last.len())),
            }
        };
        let kind = self.fs.kind(target).map_err(|e| fstat(e, 0))?;
        let is_dir = kind == Kind::Dir;
        let undo = |s: &mut Server, st: i32| {
            if created_new {
                // a node we just made for a refused open must not linger
                if let Ok(comps) = rt::paths::components(path) {
                    if let Some((last, parents)) = comps.split_last() {
                        if let Ok(p) = s.fs.walk(dir, parents) {
                            let _ = s.fs.unlink(p, last);
                        }
                    }
                }
            }
            Err(st)
        };
        if fl & flags::DIRECTORY != 0 && !is_dir {
            return undo(self, status::NOT_DIRECTORY);
        }
        if is_dir && fl & flags::DIRECTORY == 0 && !path.is_empty() {
            return undo(self, status::IS_DIRECTORY);
        }
        // Asking to write something read-only is refused (rights only shrink, and a read-only
        // node never grants WRITE or CREATE).
        let readonly = self.fs.is_readonly(target).unwrap_or(true);
        if !same_rights && readonly && want & (pr::WRITE | pr::CREATE) != 0 {
            return undo(self, denied);
        }
        if !same_rights && !is_dir && want & (pr::ENUMERATE | pr::CREATE) != 0 {
            return undo(self, status::BAD_REQUEST);
        }
        if fl & flags::TRUNCATE != 0 && (is_dir || want & pr::WRITE == 0) {
            return undo(self, status::BAD_REQUEST);
        }
        let key = match self.add_conn(account, endpoint, target, want, is_dir) {
            Ok(key) => key,
            Err(svc::Refuse::NoMemory) => return undo(self, Status::NoMemory.code()),
            Err(svc::Refuse::Quota) => return undo(self, status::QUOTA),
            // not something the port can watch (an event or a VMO passed as the "endpoint")
            Err(_) => return undo(self, status::BAD_REQUEST),
        };
        // Truncate last: nothing destructive happens unless the open succeeds.
        if fl & flags::TRUNCATE != 0 {
            self.publish_cut(target, 0);
            let r = self
                .cache
                .set_size(&mut self.kernel, &mut self.fs, target, 0);
            self.publish(target);
            if let Err(e) = r {
                self.close_conn(key);
                return Err(op_status(e));
            }
        }
        Ok(kind_byte(kind))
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
    let mut server = Server {
        fs,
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
        core: Core::new(
            port,
            POOL,
            file::MAX_MESSAGE,
            1,
            HOLD_TIMEOUT,
            rt::service::Frame::File,
        ),
        dirty_since: None,
        clock,
        link_stop: None,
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
    // The first time is waited for, by a call (nothing is being served yet, and the first changes are to carry it); later ones are
    // events of the loop.
    let sent = sys::clock_get();
    server.next_wall_sync = sent + WALL_RESYNC;
    // (the clock is optional for a volume: this first call has a deadline of fsd's own, 400 ms, and a service that is not there by then leaves
    // the times since boot until the first resync, which the registry's held open answers when the service is up; nothing here retries)
    let first = server.clock.as_mut().and_then(|c| {
        c.call_until(proto::clock::encode_now, sent + 400)
            .ok()
            .and_then(service::try_copy)
    });
    if let Some(reply) = first {
        server.set_offset(sent, &reply);
    }
    if let Some(ch) = server.clock.as_ref().map(|c| c.channel()) {
        if !server.core.watch_backend(ch, CLOCK_KEY) {
            server.clock = None;
            sys::handle_close(ch);
        }
    }
    if let Some(path) = sub {
        let Ok(comps) = rt::paths::components(&path) else {
            return 10;
        };
        match server.fs.walk(ROOT, &comps) {
            Ok(id) if server.fs.kind(id) == Ok(Kind::Dir) => server.base = id,
            _ => return 10,
        }
    }
    // The service channel (if any) is a connection to the base directory with every right the mount allows.
    if let Some(ch) = root_ch {
        let (base, allowed) = (server.base, server.allowed);
        if server.add_conn(svc::ROOT, ch, base, allowed, true).is_err() {
            return 9;
        }
    }
    for l in listeners.into_iter().flatten() {
        match server.core.add_conn(
            l,
            svc::ROOT,
            Conn {
                node: ROOT,
                rights: 0,
                is_dir: true,
                listener: true,
                memd: false,
                data: false,
                next: 0,
                ahead: 0,
            },
        ) {
            Some(_) => {}
            None => return 9,
        }
    }
    // The memory policy (T322): a connection to `memd`, if the parent gave one. The cache registers as a pager and is asked to trim when memory is short.
    if let Some(ch) = env.handle(Role::ServiceMemd) {
        let conn = Conn {
            node: ROOT,
            rights: 0,
            is_dir: true,
            listener: false,
            memd: true,
            data: false,
            next: 0,
            ahead: 0,
        };
        if let Some(key) = server.core.add_conn(ch, svc::ROOT, conn) {
            let req = proto::memd::encode_request(1, proto::memd::OP_PAGER, &0u64.to_le_bytes())
                .or_abort("memd registration");
            if server.core.send(key, req, None) != Sent::Closed {
                server.memd = Some(Memd {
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
    let _ = server.sync();
    code
}
