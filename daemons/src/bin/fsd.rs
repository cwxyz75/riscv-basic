//! The disk filesystem server (FS-SPEC section 5, step 5c): speaks the file protocol over channels, one connection per open
//! node, on top of the pure `doofs` crate and one block driver (`rt::blk::BlkDevice`, a ring). It mounts the volume at start (the
//! newest superblock slot that verifies; the free map is rebuilt by the walk), serves, and commits every few seconds, on
//! `Sync` and when its last client has gone. Single-threaded: one port, every connection bound. The file protocol's
//! request handling is `fileserver`'s (STR8), shared with `memfsd`; this file is the disk backend.
//!
//! **A file is a File over a VMO fsd is the pager of (STR10; STR3, STR4, STR17).** `fsd` is the pager (`pager_create`) of one file VMO per file that is held: made with
//! WRITER_PAYS at the first open, its content size the file's length, `fsd`'s own handle the file's **maker** (NO_HOLDERS is bound on it). An open of a file answers a duplicate of a **lender**,
//! a File over the VMO that `fsd` keeps (a read lender and a write lender, made at the first open of their kind and kept while a connection is counted at them), from which the client makes its
//! stream in its own job (`rt::fs`, libc); `GETVMO` answers a duplicate too. The file's bytes go through the streams: `READ` and `WRITE` of a file are NOT_SUPPORTED (an append is the stream's `APPEND` flag). `fsd` supplies each page of the file's blocks when a client first touches it and never touches a page of its own VMOs that may be absent. The
//! cache has no cap and no count of files of its own (IOL3, OD410): the pages are charged to the job that dirtied them (WRITER_PAYS) or to `fsd`'s, and the job's limit, `memd`'s trims and the
//! kernel's reclaim of clean pager pages bound it. (`CACHE_PAGES=<n>`, `DIRTY_PAGES=<n>` and `LAZY_WRITEBACK=1` and `GRANT_COUNT_EXIT=1` are test settings: a cap, the dirty budget in pages, no write-back started by the budget or the clock alone, so that a test meets the budget at the start of a call, and the exit code being the count of GRANT requests answered.) The logic is `doofs::cache` and `doofs::grants`; this file is the kernel half (`Kernel`) and the wiring.
//!
//! **Leave to dirty pages and writeback (STR10).** No page goes dirty unless `fsd` granted it, and **the blocks are promised before the grant** (`Fs::reserve_pages`: a full disk is `NO_SPACE`
//! at the write, never after it). A request for leave (GRANT) is served by `doofs::grants`: `max(asked, 64 pages)` in records of at most 64 pages, one promise each; spare grants come back first
//! (`pager_revoke`), then a commit once, then the refusal. A tenth of RAM may be dirty or promised for the volume: at that, a pass of writeback starts at once; at twice it, a stream write is
//! granted as far as the budget allows and refused with BUDGET, a fault's request is held while a writeback is under way, and a call for the page a held fault waits on is granted its page.
//! **A pass writes one record at a time, one transaction a record** (`Cache::write_back`: revoke the rest of the grant, `pager_query_dirty`, `Fs::write_runs`, `pager_writeback_done`), and the loop
//! serves its requests between records. A record the file system refuses puts its pages back (`pager_writeback_fail`), keeps its promise, and is tried again at the next pass and at `sync`, which
//! answers the error. The size and time of a file are the kernel's until written back (`STAT` and `FSTAT` flush nothing), and a query takes the dirty files' figures into their inodes first.
//!
//! **Why this cannot deadlock.** The server never touches a page of its own VMOs that may be absent (it reads a file's bytes from `doofs` and supplies copies), never waits for a client, and never waits for a
//! page that only a client's store or `fsd`'s own answer can make: a pass of writeback writes one record a turn and the loop serves its requests between records, a fault that waits for room is served when the
//! pass ends (a request that says it is a fault is never refused for the budget; a refusal of a call ends only calls, and the kernel asks again for a fault that joined its key, STR10 B3), and a call is refused at once (BUDGET) rather than held, so a writer that waits for `fsd` waits for a disk read or write that is under way and no more.
//!
//!
//! **Let-go (STR10).** When the last holder of a file's VMO has gone (NO_HOLDERS on the maker) its pages are written back and the VMO, the lenders and the node are let go: the kernel says when,
//! `fsd` keeps no count of holders and no list of mappers.
//!
//! **A cache miss does not block the loop (SIO3; `doofs::bcache`).** `fsd` keeps a cache of the volume's blocks. A request (a
//! client's, or the pager's) that needs a block that is not there starts the read, is set aside, and is run again from the start
//! when the block is here; meanwhile every other connection is served. Its connection is not read (`Core::park`), so a client has
//! one request under way. What would not bear a second run waits for the disk instead (`Device::commit_point`): a change once it
//! is kept, a writeback, a commit, a `GetVmo`. The reads left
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

/// The exit code of a server that could not take the pager's priority ceiling (OD395).
const EXIT_NO_CEILING: i32 = 60;

use core::ops::Bound;
use doofs::bcache::{CachedDevice, Disk, Sink, Suspended, Wait};
use doofs::cache::{Cache, Cleaned, DirtyList, OpError, PagerError, Pages, PAGE};
use doofs::grants::{Answer, Grants, RoomError, Step, Why};
use doofs::unmade::Unmade;
use doofs::{AttrType, Fs, FsError, HitSink, NodeId, Term, ROOT};
use falloc::{try_format, FMap, FSet, FString, FVec, NoMemory, OrAbort};
use fileserver::Backend as FileBackend;
use fileserver::Lent;
use fsfmt::{DevError, Device, BLOCK};
use memfs::{Error, Kind};
use proto::file::{self, op, rights as pr, status};
use proto::startup::Role;
use rt::abi::rights::{FileRights, Rights, VmoRights};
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
/// The key `fsd` binds its pager's request channel on the port with (the top bit: the runtime's keys count up from 1).
const PAGER_KEY: u64 = 1 << 63;
/// The key of a file's maker (NO_HOLDERS: nobody holds the file any more) with the node's number in its low bits.
const NOHOLD_KEY: u64 = 1 << 63 | 1 << 62;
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
/// The dirty budget of a volume is this part of the machine's pages (a tenth: STR10).
const DIRTY_BUDGET_RAM_DIV: u64 = 10;
/// The pages the page cache supplies ahead of a file read in order.
const AHEAD_PAGES: u64 = 16;
/// The rights of the File `GetVmo` gives a read-only connection: read and map the file's pages, pass the handle on. A File never has COMMIT or RESIZE (STR20).
const FILE_VMO_RIGHTS: u32 = Rights::READ.0
    | VmoRights::MAP.bits()
    | Rights::DUPLICATE.0
    | Rights::TRANSFER.0
    | Rights::INSPECT.0; // (the VMO's size, which a mapper reads: `object_get_info`'s VMO topic, AC5)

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

/// The kernel half of the page cache: the pager and the VMOs of the files that have one (the server's own handles: each is the file's **maker**, with WAIT, on which NO_HOLDERS is bound), and
/// the lenders (STR17): a File over a file's VMO for each kind of connection (read, write), duplicated for a client at its open.
struct Kernel {
    /// The pager (0 until the first open) and the user end of its request channel.
    pager: u64,
    requests: u64,
    vmos: FMap<NodeId, u64>,
    lenders: FMap<NodeId, memfs::Lenders<u64>>,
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

impl Kernel {
    fn vmo(&self, node: NodeId) -> Result<u64, PagerError> {
        self.vmos
            .get(&node)
            .copied()
            .ok_or(PagerError(Status::BadHandle.code()))
    }
}

/// The most pages one call of the pager covers (KW1): longer windows go in pieces.
const RANGE: u64 = rt::abi::limits::MAX_PAGER_RANGE_PAGES;

impl Pages for Kernel {
    fn create(&mut self, node: NodeId, bytes: u64) -> Result<(), PagerError> {
        // (a file VMO, whose pages go dirty only with a grant (STR3, STR4, STR22), with the writer paying (STR5); the call makes the VMO's maker, which is claimed for it)
        // (the place of its handle first: a VMO made is one `fsd` keeps)
        self.vmos
            .reserve(1)
            .map_err(|_| PagerError(Status::NoMemory.code()))?;
        let r = kcall(sys::pager_create_vmo(
            self.pager,
            node,
            bytes,
            rt::abi::vmo_flags::WRITER_PAYS,
        ))?;
        let _ = self.vmos.insert_reserved(node, r.a1 as u64);
        Ok(())
    }

    fn set_content_size(&mut self, node: NodeId, bytes: u64) -> Result<(), PagerError> {
        kcall(sys::vmo_set_content_size(self.vmo(node)?, bytes)).map(|_| ())
    }

    fn supply(&mut self, node: NodeId, page: u64, data: &[u8]) -> Result<(), PagerError> {
        let vmo = self.vmo(node)?;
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
        let vmo = self.vmo(node)?;
        kcall(sys::vmo_decommit(vmo, page * PAGE, count * PAGE)).map(|_| ())
    }

    fn dirty(&mut self, node: NodeId, page: u64, count: u64) -> Result<DirtyList, PagerError> {
        let vmo = self.vmo(node)?;
        let mut list = DirtyList::default();
        let (mut at, end) = (page, page + count);
        while at < end {
            let piece_end = end.min(at + RANGE);
            // (the header of a file VMO: the content size and the time, then the pairs; at most this many runs a call: ask again after the last one if there are more)
            let mut words = [0u64; 2 + 2 * 256];
            let r = kcall(sys::pager_query_dirty(
                self.pager,
                vmo,
                at * PAGE,
                (piece_end - at) * PAGE,
                words.as_mut_ptr().cast(),
                256,
            ))?;
            list.content_size = words[0];
            list.modified_ns = words[1];
            let (got, avail) = (r.a1, r.a2);
            for i in 0..got.min(256) {
                let (first, pages) = (words[2 + 2 * i] / PAGE, words[3 + 2 * i] / PAGE);
                if !list.runs.add(first, pages) {
                    return Err(PagerError(Status::NoMemory.code()));
                }
            }
            if avail > got && got > 0 {
                let Some(&(a, n)) = list.runs.last() else {
                    break;
                };
                at = a + n;
            } else {
                at = piece_end;
            }
        }
        Ok(list)
    }

    fn writeback_begin(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        let vmo = self.vmo(node)?;
        let (mut at, end, mut moved) = (page, page + count, 0u64);
        while at < end {
            let n = (end - at).min(RANGE);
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

    fn writeback_done(
        &mut self,
        node: NodeId,
        page: u64,
        count: u64,
    ) -> Result<Cleaned, PagerError> {
        let vmo = self.vmo(node)?;
        let (mut at, end, mut done) = (page, page + count, Cleaned::default());
        while at < end {
            let n = (end - at).min(RANGE);
            let r = kcall(sys::pager_writeback_done(
                self.pager,
                vmo,
                at * PAGE,
                n * PAGE,
            ))?;
            done.clean += r.a1 as u64;
            done.unpaid += r.a2 as u64;
            at += n;
        }
        Ok(done)
    }

    fn writeback_fail(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        let vmo = self.vmo(node)?;
        let (mut at, end, mut n) = (page, page + count, 0u64);
        while at < end {
            let m = (end - at).min(RANGE);
            n += kcall(sys::pager_writeback_fail(
                self.pager,
                vmo,
                at * PAGE,
                m * PAGE,
            ))?
            .a1 as u64;
            at += m;
        }
        Ok(n)
    }

    fn read_page(&mut self, node: NodeId, page: u64, buf: &mut [u8]) -> Result<(), PagerError> {
        let vmo = self.vmo(node)?;
        // (a page that is dirty or in transit: the kernel keeps it, so this never waits for the pager)
        kcall(sys::vmo_read(vmo, page * PAGE, buf.as_mut_ptr(), buf.len())).map(|_| ())
    }

    fn grant(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        let vmo = self.vmo(node)?;
        kcall(sys::pager_grant(self.pager, vmo, page * PAGE, count * PAGE)).map(|r| r.a1 as u64)
    }

    fn revoke(&mut self, node: NodeId, page: u64, count: u64) -> Result<u64, PagerError> {
        let vmo = self.vmo(node)?;
        kcall(sys::pager_revoke(
            self.pager,
            vmo,
            page * PAGE,
            count * PAGE,
        ))
        .map(|r| r.a1 as u64)
    }

    fn revoke_idle(
        &mut self,
        node: NodeId,
        page: u64,
        count: u64,
    ) -> Result<Option<u64>, PagerError> {
        let vmo = self.vmo(node)?;
        let r = sys::pager_revoke_idle(self.pager, vmo, page * PAGE, count * PAGE);
        if r.status == Status::ShouldWait.code() {
            return Ok(None);
        }
        kcall(r).map(|r| Some(r.a1 as u64))
    }

    fn fail_grant(&mut self, node: NodeId, page: u64, count: u64, status: i32) {
        if let Some(&vmo) = self.vmos.get(&node) {
            let _ = sys::pager_fail_grant(self.pager, vmo, page * PAGE, count * PAGE, status);
        }
    }
}

/// The status of a refused write or truncate: the file system's, or the kernel's own (a page it would not drop).
/// A finished `MakeRoom`: the figures of its reply, or the status that ended it.
fn room_result(r: Result<(u64, u64), RoomError>) -> Result<file::room::Answer, i32> {
    match r {
        Ok((allowed, written)) => Ok(file::room::Answer { allowed, written }),
        Err(RoomError::Op(e)) => Err(op_status(e)),
        // (the kernel's statuses that a grant carries are this list's on the wire: FILE-STATUS)
        Err(RoomError::Status(st)) if st == doofs::grants::status::NO_SPACE => {
            Err(file::status::NO_SPACE)
        }
        Err(RoomError::Status(st)) if st == doofs::grants::status::QUOTA => {
            Err(file::status::QUOTA)
        }
        Err(RoomError::Status(_) | RoomError::Query) => Err(status::IO_ERROR),
        Err(RoomError::Gone) => Err(status::NOT_FOUND),
    }
}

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
}

impl Ext {
    /// A client's connection.
    const FILE: Ext = Ext {
        listener: false,
        memd: false,
    };
}

type FConn = fileserver::Conn<NodeId, Ext>;

/// What `fsd` knows of `memd`: the connection's key and what it last reported.
use fileserver::memd::Report as Memd;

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
    /// The requests for leave to dirty pages, and the writeback of what they allowed (STR10): the records of grants, the budget, the held faults.
    grants: Grants,
    /// A writeback pass is under way: one record is written at each turn of the loop, so that requests are served between runs.
    pass: bool,
    /// The files whose last writeback failed (a full disk, a device error): their pages are dirty and promised, and `sync` of them answers the error. Tried again at the next pass.
    /// It has room for every file with a VMO, made with the VMO.
    failing: FSet<NodeId>,
    /// The first error of the last writeback, for `sync` to answer (0 none).
    last_error: i32,
    /// The tick of the first change not yet committed (`None`: nothing to commit).
    dirty_since: Option<u64>,
    /// What a forwarded open is connected to, and the most rights it may have (`ro` and `sub=` of the mount table).
    base: NodeId,
    allowed: u32,
    /// The files whose last holder has gone and the handler has not asked about ([`Backend::take_let_go`]).
    let_go: FVec<NodeId>,
    /// The wall clock (`/svc/clock`), if the volume manager gave a view of it: file times are the service's time, kept as an
    /// offset to the monotonic clock and re-read every `WALL_RESYNC` ticks. Without it they are nanoseconds since boot.
    /// One request outstanding at most; its token is the tick it was sent at.
    clock: Option<Backend<u64>>,
    wall_offset: u64,
    /// The offset has been taken from the clock service (once).
    wall_set: bool,
    /// A leak of promise blocks was said.
    leak_said: bool,
    /// The `MakeRoom` requests that wait (STR10, OD451): the reply is kept under a tag, and given when `doofs::grants` has made room. The reply is parked as a slow read's is: the loop serves others between records.
    rooms: FMap<u64, (fileserver::Req, u32)>,
    next_room: u64,
    /// The holds on nodes (`Fs::retain`) not yet given back: one for each connection and each file with a VMO.
    holds: usize,
    /// Nodes let go whose freeing was refused for memory (FA7): tried again at the next request and at the next turn of the loop. It has room for every
    /// hold, had when the hold is taken, so that letting go needs none.
    unfreed: FVec<NodeId>,
    /// Files an open made and then refused, whose unlink was refused for memory: tried again as `unfreed` is, and before a request is handed one.
    unmade: Unmade,
    /// Where a query builds each hit's path (a reply's size, had at startup).
    query_path: FVec<u8>,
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
        // (what could not be freed for want of memory is tried again before the request, outside its attempt)
        self.srv.backend.retry_frees();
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
        if key & NOHOLD_KEY == NOHOLD_KEY {
            // the last holder of a file's VMO has gone (its maker's level)
            v.no_holders(key & !NOHOLD_KEY);
        } else if key == PAGER_KEY {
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
        // (a file let go here returns what its exec Files were charged)
        self.srv.sweep_let_go();
    }

    fn next_deadline(&mut self) -> Option<u64> {
        let v = &mut self.srv.backend;
        // (a block taken by a call that waited for the disk has no event left to wake the loop)
        if v.suspended.any_ready(v.fs.device_mut()) || v.pass {
            // (or a writeback pass under way: one record at each turn, so that the requests are served between runs)
            return Some(0);
        }
        let commit = v
            .dirty_since
            .filter(|_| !v.grants.lazy())
            .map(|t| t + COMMIT_INTERVAL);
        let report = v
            .memd
            .as_ref()
            .and_then(|m| m.due(v.cache.resident(), REPORT_INTERVAL));
        match (commit, report) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn tick(&mut self) {
        self.srv.backend.retry_frees();
        // (a writeback that let a file go, in this pass or in a request's: its exec Files' charges go back)
        self.srv.sweep_let_go();
        self.report_to_memd(false);
        if let Some(t) = self
            .srv
            .backend
            .dirty_since
            .filter(|_| !self.srv.backend.grants.lazy())
        {
            if sys::clock_get() >= t + COMMIT_INTERVAL {
                // (a commit waits for the disk: a reply kept back goes first)
                self.srv.link.flush();
                self.srv.backend.sync_all();
                self.srv.backend.serve_rooms();
            }
        }
        let v = &mut self.srv.backend;
        if v.pass {
            // (a reply kept back goes first: the record waits for the disk)
            self.srv.link.flush();
            self.srv.backend.pass_step();
        }
        self.answer_rooms();
        self.run_ready();
    }
}

impl Fsd {
    /// Answer the `MakeRoom` requests that are finished (`doofs::grants` finishes them as the queue is served: after a record, at the end of a pass, by a `sync`).
    fn answer_rooms(&mut self) {
        while let Some(d) = self.srv.backend.grants.next_done() {
            let Some((rq, txid)) = self.srv.backend.rooms.remove(&d.tag) else {
                continue;
            };
            self.srv.room_done(rq, txid, room_result(d.result));
        }
    }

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
        self.begin_attempt(runs);
        self.cache
            .serve_run(&mut self.kernel, &mut self.fs, node, page, count);
        if let Some(wait) = self.fs.device_mut().end(runs) {
            let parked =
                self.suspended
                    .push(self.fs.device_mut(), wait, Work::Page { node, page, count });
            // (the place was made before the attempt; were there none, the page is served where it stands, never dropped)
            if parked.is_err() {
                self.fs.device_mut().begin(fileserver::NEVER_MISS);
                self.cache
                    .serve_run(&mut self.kernel, &mut self.fs, node, page, count);
                let _ = self.fs.device_mut().end(fileserver::NEVER_MISS);
            }
        }
    }

    /// Start an attempt at a request that has been run `runs` times. The place to park it is had first: with none, it waits for what it misses
    /// where it stands.
    fn begin_attempt(&mut self, runs: u32) {
        let parkable = self.suspended.reserve(self.fs.device_mut()).is_ok();
        self.fs.device_mut().begin(if parkable {
            runs
        } else {
            fileserver::NEVER_MISS
        });
    }

    /// Hold `node` (a connection, a VMO), with the room to list it if its freeing is later refused.
    fn hold(&mut self, node: NodeId) -> Result<(), FsError> {
        self.unfreed.try_reserve(self.holds + 1)?;
        self.fs.retain(node)?;
        self.holds += 1;
        Ok(())
    }

    /// Let a hold go. It allocates nothing of its own; a node that could not be freed for want of memory is listed, and freed later (a mount reaps
    /// it too).
    fn let_go(&mut self, node: NodeId) {
        self.holds = self.holds.saturating_sub(1);
        if self.fs.release(node) == Err(FsError::Fs(Error::NoMemory)) {
            // (into the room its hold made)
            let listed = self.unfreed.try_push(node);
            debug_assert!(listed.is_ok());
        }
    }

    /// Try again what was refused for memory: each at most once, and no more after a refusal.
    fn retry_frees(&mut self) {
        let short = Err(FsError::Fs(Error::NoMemory));
        while let Some(&node) = self.unfreed.last() {
            if self.fs.reap_unheld(node) == short {
                return;
            }
            self.unfreed.pop();
            self.changed();
        }
        if self.unmade.retry(&mut self.fs) {
            self.changed();
        }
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
        m.request(resident, t, REPORT_INTERVAL, now)
            .map(|req| (m.key, req))
    }

    /// Serve the requests the kernel has written on the pager's channel (a bounded batch per wake-up, so that the connections are not starved): a page nobody supplied (READ) and leave to dirty
    /// pages (GRANT). The notice that a page went dirty (WRITEBACK) says nothing the grants did not (every dirty page was granted, and a grant has a record), but a `MakeRoom` that waits for a grant nothing was stored under looks again at it.
    fn page_requests(&mut self) {
        // (whatever the requests were, the rooms that wait are looked at once when the batch is done: a "look again" notice the kernel could not write is not what a room waits for, T394)
        let mut woke = false;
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
                break;
            }
            woke = true;
            let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
            let (node, offset, len, kind, who) = (w(0), w(1), w(2), w(3), w(4));
            if kind == rt::abi::pager::READ {
                self.page_in(node, offset / PAGE, len / PAGE, 0);
            } else if kind == rt::abi::pager::GRANT && who == rt::abi::pager::UNUSED {
                // (the "look again" notice, not a request (T394, the pull rule): a file that was busy to the idle-only revoke is idle now, or the notice is late or twice: a room that waits looks again)
                self.serve_rooms();
            } else if kind == rt::abi::pager::GRANT {
                self.grant_request(node, offset, len, who == 1);
            } else if kind == rt::abi::pager::WRITEBACK {
                // (a page went dirty: a `MakeRoom` that waited for a grant nothing was stored under looks again, T394)
                self.serve_rooms();
            }
        }
        if woke {
            self.serve_rooms();
        }
    }

    /// Look again at the `MakeRoom` requests that wait (a grant was answered, a page went dirty, a file went), and start a pass if one of them now waits for a record.
    fn serve_rooms(&mut self) {
        let wall = self.wall();
        self.grants
            .serve_held(&mut self.kernel, &mut self.cache, &mut self.fs, wall);
        if self.grants.wants_writeback() && !self.pass {
            self.begin_pass();
        }
    }

    /// The wall clock's offset to the kernel's: what a file's time, which the kernel keeps on its own clock, is added to.
    fn wall(&self) -> u64 {
        self.wall_offset
    }

    /// A request for leave: the checks are `doofs::grants`' (the blocks are promised first, spare grants come back, the budget, a fault is held and a call refused); this answers the kernel and
    /// notes that there is something to write.
    fn grant_request(&mut self, node: u64, offset: u64, length: u64, fault: bool) {
        // (a grant is not a client's request: it is answered here, and a commit or a writeback it makes is waited for here, with the replies kept back going when the loop is back to them)
        if !self.cache.has(node) {
            return;
        }
        let wall = self.wall();
        let answer = self.grants.request(
            &mut self.kernel,
            &mut self.cache,
            &mut self.fs,
            wall,
            node,
            offset,
            length,
            fault,
        );
        match answer {
            Answer::Granted(_) => {
                self.changed();
            }
            Answer::Refused(_) | Answer::Held => {}
        }
        self.serve_rooms();
    }

    /// Start a writeback pass: each turn of the loop writes one record, the oldest first.
    fn begin_pass(&mut self) {
        if self.grants.dirty_files() == 0 {
            return;
        }
        self.grants.begin_pass();
        self.pass = true;
        self.last_error = 0;
    }

    /// One record of the pass, with the time of the change (STR10: one transaction, then the loop looks at its requests again). `false` when the pass is over.
    fn pass_step(&mut self) -> bool {
        if !self.pass {
            return false;
        }
        self.stamp();
        let wall = self.wall();
        match self
            .grants
            .step(&mut self.kernel, &mut self.cache, &mut self.fs, wall)
        {
            Step::Done(node, _) => {
                self.changed();
                self.retry_let_go(node);
                true
            }
            Step::Failed(node, e) => {
                self.note_failing(node);
                self.last_error = op_status(e);
                self.changed();
                true
            }
            Step::Idle => {
                self.pass = false;
                false
            }
        }
    }

    /// `node`'s writeback failed (its room in the list was made with its VMO).
    fn note_failing(&mut self, node: NodeId) {
        let _ = self.failing.insert_reserved(node);
    }

    /// The pager, made at the first open: its request channel is watched on the port.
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

    /// The VMO of file `node` of `len` bytes (`fsd`'s own handle: the file's maker), made now if this is the first use. The VMO holds a reference to the node while it lives, so a file that is
    /// unlinked while somebody holds it keeps its bytes; NO_HOLDERS on the maker says when nobody does (STR10: the let-go).
    fn file_vmo(&mut self, node: NodeId, len: u64) -> Result<u64, i32> {
        // (what follows is not run twice)
        if !self.fs.device_mut().commit_point() {
            return Err(status::IO_ERROR);
        }
        self.ensure_pager()?;
        if !self.cache.has(node) {
            // (every file with a VMO has its place in the list of failed writebacks)
            self.failing
                .fit_for(self.kernel.vmos.len() + 1)
                .map_err(no_memory)?;
            self.hold(node).map_err(|e| fstat(e, 0))?;
            // (a refusal by the kernel, the job's objects or kernel bytes, answers as it is: QUOTA or NO_MEMORY)
            if let Err(e) = self.cache.open(&mut self.kernel, node, len) {
                self.let_go(node);
                return Err(e.0);
            }
            let maker = self
                .kernel
                .vmos
                .get(&node)
                .copied()
                .ok_or(Status::BadState.code())?;
            // (the level is up while nobody holds the file: the first report is that, and the oneshot is armed again at every lender made)
            let b = sys::port_bind_flags(
                self.port,
                maker,
                rt::abi::signals::NO_HOLDERS,
                NOHOLD_KEY | node,
                rt::abi::port_flags::ONESHOT,
            );
            if b.status != 0 {
                self.cache.close(node);
                if let Some(v) = self.kernel.vmos.remove(&node) {
                    sys::handle_close(v);
                }
                self.let_go(node);
                return Err(b.status);
            }
        }
        self.kernel
            .vmos
            .get(&node)
            .copied()
            .ok_or(Status::BadState.code())
    }

    /// The rights of a duplicate of a lender for a connection: READ if it reads, WRITE if it writes and the lender is the write lender, and always MAP, INSPECT, DUPLICATE and TRANSFER (never COMMIT,
    /// RESIZE or WAIT: a File has none).
    fn lender_rights(read: bool, write: bool) -> u32 {
        let base = FILE_VMO_RIGHTS & !Rights::READ.0;
        base | (u32::from(read) * Rights::READ.0) | (u32::from(write) * Rights::WRITE.0)
    }

    /// The File the exec form of `GETVMO` answers: one of its own for each request, with READ, MAP, EXECUTE, INSPECT, DUPLICATE and TRANSFER and never WRITE.
    /// The server keeps no handle to it, so that the kernel's `exec_out` of the file counts only what clients hold and map.
    fn exec_file(&mut self, node: NodeId, len: u64) -> Result<u64, i32> {
        let maker = self.file_vmo(node, len)?;
        let rights = Self::lender_rights(true, false) | FileRights::EXECUTE.bits();
        let v = sys::file_create(maker, u64::from(rights), 0);
        // (the binding is oneshot: armed again now that something was made from the VMO, and quiet while it lives)
        let _ = sys::port_rearm(self.port, NOHOLD_KEY | node);
        if v.status != 0 {
            return Err(v.status);
        }
        Ok(v.a1 as u64)
    }

    /// A duplicate of the lender of kind `write` of `node`, made if the file has none, with the rights of the connection, and the connection counted at it. Nothing is counted if a step fails.
    fn dup_lender(&mut self, node: NodeId, len: u64, read: bool, write: bool) -> Result<u64, i32> {
        let maker = self.file_vmo(node, len)?;
        let existing = self
            .kernel
            .lenders
            .get(&node)
            .and_then(|l| l.handle(write).copied());
        let (l, fresh) = match existing {
            Some(l) => (l, false),
            None => {
                if !self.kernel.lenders.contains_key(&node) {
                    self.kernel
                        .lenders
                        .try_insert(node, Default::default())
                        .map_err(no_memory)?;
                }
                let v = sys::file_create(maker, u64::from(Self::lender_rights(true, write)), 0);
                // (the binding is oneshot: armed again now that something was made from the VMO, and quiet while the lender lives)
                let _ = sys::port_rearm(self.port, NOHOLD_KEY | node);
                if v.status != 0 {
                    return Err(v.status);
                }
                let h = v.a1 as u64;
                if let Some(ls) = self.kernel.lenders.get_mut(&node) {
                    ls.put(write, h);
                }
                (h, true)
            }
        };
        let d = sys::handle_duplicate(l, Self::lender_rights(read, write));
        if d.status != 0 {
            if fresh {
                // (a lender nobody was counted at is taken back whole)
                if let Some(h) = self
                    .kernel
                    .lenders
                    .get_mut(&node)
                    .and_then(|ls| ls.drop_unused(write))
                {
                    sys::handle_close(h);
                }
                let _ = sys::port_rearm(self.port, NOHOLD_KEY | node);
            }
            return Err(d.status);
        }
        if let Some(ls) = self.kernel.lenders.get_mut(&node) {
            ls.lend(write);
        }
        Ok(d.a1 as u64)
    }

    /// One of the kernel's counts of the holders of `node`'s VMO (0 for a file that has none).
    fn holders_of(&self, node: NodeId, count: fn(&rt::abi::info::VmoInfo) -> u64) -> u32 {
        let Some(&v) = self.kernel.vmos.get(&node) else {
            return 0;
        };
        let mut buf = [0u8; rt::abi::info::VmoInfo::BYTES];
        if sys::object_get_info(v, rt::abi::info::VMO, &mut buf).status != 0 {
            return u32::MAX;
        }
        u32::try_from(count(&rt::abi::info::VmoInfo::from_bytes(&buf))).unwrap_or(u32::MAX)
    }

    /// A connection counted at a lender has ended (or its open failed after it was counted): the count falls, and the lender is closed at the last one. The file is looked at for NO_HOLDERS after.
    fn unlend_node(&mut self, node: NodeId, lent: Lent) {
        let write = match lent {
            Lent::None => return,
            Lent::Read => false,
            Lent::Write => true,
        };
        let gone = self
            .kernel
            .lenders
            .get_mut(&node)
            .and_then(|l| l.unlend(write));
        if let Some(h) = gone {
            // (a client that still holds a duplicate keeps the File alive: the file stays held until the client lets go, and NO_HOLDERS says when)
            sys::handle_close(h);
            let _ = sys::port_rearm(self.port, NOHOLD_KEY | node);
        }
    }

    /// The last holder of `node`'s VMO has gone (the level NO_HOLDERS of its maker): the file's pages are written back, and the VMO, the lenders and the node are let go. A report that a stream or a
    /// lender made since has taken down is armed again. A file whose writeback fails stays (it is dirty and promised) and is let go when a later writeback succeeds; an unlinked file nobody can read
    /// again is let go with its pages.
    fn no_holders(&mut self, node: NodeId) {
        if !self.cache.has(node) {
            return;
        }
        let Some(&v) = self.kernel.vmos.get(&node) else {
            return;
        };
        let mut buf = [0u8; rt::abi::info::VmoInfo::BYTES];
        if sys::object_get_info(v, rt::abi::info::VMO, &mut buf).status == 0
            && rt::abi::info::VmoInfo::from_bytes(&buf).outside != 0
        {
            let _ = sys::port_rearm(self.port, NOHOLD_KEY | node);
            return;
        }
        self.stamp();
        let wall = self.wall();
        let r = self.grants.flush_file(
            &mut self.kernel,
            &mut self.cache,
            &mut self.fs,
            node,
            wall,
            true,
        );
        if r.is_err() && self.fs.links(node) != Ok(0) {
            // (the pages are the file's only copy: it stays, and the next pass tries again)
            self.note_failing(node);
            self.changed();
            return;
        }
        self.failing.remove(&node);
        self.grants.forget(&mut self.fs, node);
        self.serve_rooms();
        if let Some(ls) = self.kernel.lenders.remove(&node) {
            for write in [false, true] {
                if let Some(&h) = ls.handle(write) {
                    sys::handle_close(h);
                }
            }
        }
        self.cache.close(node);
        if let Some(v) = self.kernel.vmos.remove(&node) {
            sys::handle_close(v);
        }
        self.let_go(node);
        // (no room to note it: the charges of its exec Files are trimmed at the next refusal)
        let _ = self.let_go.try_push(node);
        self.changed();
    }

    /// The size and time of `node` as they are now: the kernel's for a file that has a VMO (a stream write or a store made them; they are the file system's after a writeback), else the file
    /// system's. The time is on the wall clock.
    fn figures_of(&mut self, node: NodeId) -> Result<(u64, u64), i32> {
        let wall = self.wall();
        if let Some(Ok((size, ns))) = self.cache.figures(&mut self.kernel, node) {
            let mtime = if ns == 0 {
                self.fs.mtime(node).map_err(|e| fstat(e, 0))?
            } else {
                ns.saturating_add(wall)
            };
            return Ok((size, mtime));
        }
        let size = self.fs.size(node).map_err(|e| fstat(e, 0))?;
        let mtime = self.fs.mtime(node).map_err(|e| fstat(e, 0))?;
        Ok((size, mtime))
    }

    /// Take the kernel's size and time of every file that may be dirty into its inode, so that an index over size or time (a query, `make_index`) sees the files as they are. The pages stay
    /// where they are: only the figures. A refusal (no room for the inode) leaves the old figures.
    fn take_figures(&mut self) {
        self.stamp();
        let wall = self.wall();
        let mut after = 0;
        while let Some((stamp, node)) = self.grants.next_file(after) {
            after = stamp;
            let Some(Ok((size, ns))) = self.cache.figures(&mut self.kernel, node) else {
                continue;
            };
            // (with no size to compare with, the file is left as it is: a stale figure, never a cut)
            let Ok(old) = self.fs.size(node) else {
                continue;
            };
            if size > old
                || (ns != 0
                    && self
                        .fs
                        .mtime(node)
                        .is_ok_and(|m| m != ns.saturating_add(wall)))
            {
                if ns != 0 {
                    self.fs.set_time(ns.saturating_add(wall));
                }
                let _ = self.fs.set_size(node, size.max(old));
                self.cache.grown(node, size.max(old));
            }
        }
    }

    /// A connection has closed: its hold on the node goes, and its count at the file's lender.
    fn gone(&mut self, c: FConn) {
        self.unlend_node(c.node, c.lent);
        self.let_go(c.node);
        self.changed();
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
            // (taken once: the kernel keeps a file's time on its own clock, and the wall time of a change must be the same whenever it is asked for, so the offset that converts it is not moved by a later
            // answer (a stat of an open file would move by the drift every thirty seconds). A later answer is not applied; the clock's drift over a run is not corrected in file times.)
            if quality != proto::clock::quality::UNSET && !self.wall_set {
                self.wall_offset = nanos.saturating_sub(sent.saturating_mul(1_000_000));
                self.wall_set = true;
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

    /// A change of the tree (create, mkdir, symlink, unlink, rename, attribute set or remove, make_index) that finds the volume full, when what is dirty holds blocks promised to its pages: the dirty pages are written back (which gives the promises back, as a write
    /// does) and the change is tried once more. A volume that is full with nothing dirty stays full: the second answer is the answer.
    fn after_writeback<T>(
        &mut self,
        mut op: impl FnMut(&mut Self) -> Result<T, FsError>,
        name_len: usize,
    ) -> Result<T, i32> {
        match op(self) {
            Err(FsError::NoSpace) if self.grants.dirty_pages() > 0 => {
                // (a block this attempt missed is read by the request's re-run: the pass would read it synchronously and fail on the pretence of the miss)
                if !self.fs.device_mut().commit_point() {
                    return Err(status::IO_ERROR);
                }
                self.flush();
                op(self).map_err(|e| fstat(e, name_len))
            }
            r => r.map_err(|e| fstat(e, name_len)),
        }
    }

    /// Write back everything that is dirty (the commit interval, `sync`, the end): a whole pass, now. They are not durable until the next commit. The first error's status, 0 if none: pages the
    /// file system would not take stay dirty, promised, and are tried again.
    fn flush(&mut self) -> i32 {
        // (what is written back carries the time of the change)
        self.stamp();
        let wall = self.wall();
        self.pass = false;
        match self
            .grants
            .flush_all(&mut self.kernel, &mut self.cache, &mut self.fs, wall)
        {
            Ok(()) => {
                self.last_error = 0;
                self.changed();
                // (each once: one that fails again is put back behind the place reached)
                let mut from = None;
                loop {
                    let next = self
                        .failing
                        .range_from(from.as_ref().map_or(Bound::Unbounded, Bound::Excluded))
                        .next()
                        .copied();
                    let Some(node) = next else {
                        break;
                    };
                    from = Some(node);
                    self.failing.remove(&node);
                    self.no_holders(node);
                }
                0
            }
            Err(e) => {
                self.changed();
                self.last_error = op_status(e);
                self.last_error
            }
        }
    }

    /// `flush` for one file. `serve`: the held faults are served after it (not before a cut: a page granted just before the file is cut would be lost with it).
    fn flush_file(&mut self, node: NodeId, serve: bool) -> i32 {
        self.stamp();
        let wall = self.wall();
        match self.grants.flush_file(
            &mut self.kernel,
            &mut self.cache,
            &mut self.fs,
            node,
            wall,
            serve,
        ) {
            Ok(()) => {
                self.changed();
                // (not inside a cut: the let-go would close the file's VMO and node under the call that is cutting it; the next writeback that succeeds for it tries again)
                if serve {
                    self.retry_let_go(node);
                }
                0
            }
            Err(e) => op_status(e),
        }
    }

    /// A writeback of `node` succeeded: if it had failed before it may be a file whose last holder went and whose let-go was put off for it (`no_holders`), and the let-go is tried again (the report of
    /// NO_HOLDERS is one-shot and was spent).
    fn retry_let_go(&mut self, node: NodeId) {
        if self.failing.remove(&node) {
            self.no_holders(node);
        }
    }

    /// A promise dropped with blocks in it is a bug: it is said on the debug line, once (and stops a debug build, which is what the boots run).
    fn check_promises(&mut self) {
        let leaked = doofs::leaked_promise_blocks();
        if leaked != 0 && !self.leak_said {
            self.leak_said = true;
            let _ = sys::debug_write(b"fsd: promise blocks were leaked\n");
            debug_assert_eq!(leaked, 0, "fsd leaked promise blocks");
        }
    }

    /// Make everything so far durable: the pages written through streams and mappings first, then the commit.
    fn sync_all(&mut self) -> i32 {
        let wb = self.flush();
        self.retry_frees();
        match self.fs.commit() {
            Ok(()) => {
                // (the tripwire of the promises: every one is given back or spent; a dropped one keeps its blocks out of reach for good)
                self.check_promises();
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
        self.begin_attempt(runs);
    }

    fn end(&mut self, runs: u32) -> Option<Wait> {
        self.fs.device_mut().end(runs)
    }

    fn park(&mut self, token: fileserver::Token, wait: Wait) {
        let parked = self
            .suspended
            .push(self.fs.device_mut(), wait, Work::Request(token));
        debug_assert!(parked.is_ok(), "the place was made before the attempt");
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

    fn conn_added(&mut self, node: NodeId) -> Result<(), i32> {
        self.hold(node).map_err(|e| fstat(e, 0))?;
        self.stamp();
        Ok(())
    }

    fn conn_unadded(&mut self, node: NodeId) {
        self.let_go(node);
    }

    fn conn_closed(&mut self, conn: FConn) {
        self.gone(conn);
    }

    fn kind(&mut self, node: NodeId) -> Result<fileserver::Kind, i32> {
        self.fs.kind(node).map(kind_of).map_err(|e| fstat(e, 0))
    }

    fn lookup(&mut self, dir: NodeId, name: &[u8]) -> Result<NodeId, i32> {
        let listed = self.unmade.len();
        let admitted = self.unmade.admit(&mut self.fs, dir, name);
        if self.unmade.len() != listed {
            self.changed();
        }
        admitted
            .and_then(|()| self.fs.lookup(dir, name))
            .map_err(|e| fstat(e, name.len()))
    }

    fn walk(&mut self, root: NodeId, comps: &[&[u8]]) -> Result<NodeId, i32> {
        self.fs.walk(root, comps).map_err(|e| fstat(e, 0))
    }

    fn read_link(&mut self, node: NodeId, out: &mut falloc::FVec<u8>) -> Result<(), i32> {
        let t = self.fs.read_link(node).map_err(|e| fstat(e, 0))?;
        out.try_extend_from_slice(&t).map_err(no_memory)
    }

    fn create_file(&mut self, dir: NodeId, name: &[u8]) -> Result<NodeId, i32> {
        // (what taking the file back would need, before it is made)
        self.unmade.prepare(name).map_err(no_memory)?;
        self.after_writeback(|s| s.fs.create_file(dir, name), name.len())
    }

    fn uncreate(&mut self, dir: NodeId, name: &[u8], node: NodeId) {
        if self.unlink(dir, name) == Err(Status::NoMemory.code()) {
            self.unmade.keep(dir, node);
        }
    }

    fn mkdir(&mut self, dir: NodeId, name: &[u8]) -> Result<(), i32> {
        self.after_writeback(|s| s.fs.mkdir(dir, name).map(|_| ()), name.len())
    }

    fn unlink(&mut self, dir: NodeId, name: &[u8]) -> Result<(), i32> {
        self.after_writeback(|s| s.fs.unlink(dir, name), name.len())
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
        let listed = self.unmade.len();
        let admitted = self
            .unmade
            .admit_rename(&mut self.fs, (from, from_name), (to, to_name));
        if self.unmade.len() != listed {
            self.changed();
        }
        admitted.map_err(|e| fstat(e, to_name.len().max(from_name.len())))?;
        self.after_writeback(
            |s| {
                // a symlink must not end up where its target would climb above this connection's root (T117 8)
                let moved = s.fs.lookup(from, from_name)?;
                if s.fs.kind(moved)? == Kind::Symlink {
                    let target = s.fs.read_link(moved)?;
                    let depth = s.fs.depth_below(to, root)?;
                    file::check_link_target(&target, depth)
                        .map_err(|_| FsError::Fs(Error::BadTarget))?;
                }
                // EXCLUSIVE: the target name must be free (an existing one answers EXISTS and nothing moves)
                if exclusive {
                    s.fs.rename_noreplace(from, from_name, to, to_name)
                } else {
                    s.fs.rename(from, from_name, to, to_name)
                }
            },
            to_name.len().max(from_name.len()),
        )
    }

    fn symlink(
        &mut self,
        root: NodeId,
        dir: NodeId,
        name: &[u8],
        target: &[u8],
    ) -> Result<(), i32> {
        self.after_writeback(
            |s| s.fs.symlink(dir, name, target, root).map(|_| ()),
            name.len(),
        )
    }

    fn is_readonly(&mut self, node: NodeId) -> Result<bool, i32> {
        self.fs.is_readonly(node).map_err(|e| fstat(e, 0))
    }

    fn read_dir(
        &mut self,
        dir: NodeId,
        cookie: Option<&[u8]>,
        max: usize,
        visit: &mut dyn FnMut(&[u8], fileserver::Kind, u64) -> bool,
    ) -> Result<(), i32> {
        let mut left = max;
        self.fs
            .read_dir_visit(dir, cookie, &mut |name, k, id| {
                if left == 0 {
                    return false;
                }
                left -= 1;
                visit(name, kind_of(k), id + 1)
            })
            .map_err(|e| fstat(e, 0))
    }

    /// What `STAT` says about `id`: the kind, size, time and the advisory POSIX attributes (USER-VIEW-SPEC section 6). The size and time of a file that has a VMO are the kernel's (what a stream write or
    /// a mapped store made them, written back or not): nothing is flushed for a `stat` (STR10).
    fn stat(&mut self, id: NodeId) -> Result<file::StatInfo, i32> {
        let e = |e| fstat(e, 0);
        let kind = self.fs.kind(id).map_err(e)?;
        let (size, mtime) = self.figures_of(id)?;
        // (an attribute that could not be read for want of memory is not an attribute the file does not have)
        let mut get = |name: &[u8]| match self.fs.attr_get(id, name) {
            Ok((_, v)) => Ok(Some(v)),
            Err(e @ FsError::Fs(Error::NoMemory)) => Err(fstat(e, 0)),
            Err(_) => Ok(None),
        };
        let mode = file::attr_u32(get(file::ATTR_POSIX_MODE)?.as_deref());
        let uid = file::attr_u32(get(file::ATTR_POSIX_UID)?.as_deref());
        let gid = file::attr_u32(get(file::ATTR_POSIX_GID)?.as_deref());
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
        self.figures_of(node).map(|(size, _)| size)
    }

    fn set_size(&mut self, node: NodeId, size: u64) -> Result<(), i32> {
        // (what follows is not run twice: an attempt that missed a block is run again)
        if self.cache.has(node) {
            if !self.fs.device_mut().commit_point() {
                return Err(status::IO_ERROR);
            }
            // (the file's dirty pages go first: a cut loses nothing the disk should have, and what the file system sizes is what the file is)
            let st = self.flush_file(node, false);
            if st != 0 {
                return Err(st);
            }
        }
        let mut r = self
            .cache
            .set_size(&mut self.kernel, &mut self.fs, node, size);
        // (a volume full of promises: the other files' dirty pages are written back, and the cut or growth is tried once more, as for a create)
        if matches!(r, Err(OpError::Fs(FsError::NoSpace))) && self.grants.dirty_pages() > 0 {
            // (a pass that serves nothing and lets nothing go: a page granted just before the cut would be lost with it)
            self.stamp();
            let wall = self.wall();
            let _ = self.grants.flush_all_serving(
                &mut self.kernel,
                &mut self.cache,
                &mut self.fs,
                wall,
                false,
            );
            self.changed();
            r = self
                .cache
                .set_size(&mut self.kernel, &mut self.fs, node, size);
            self.serve_rooms();
        }
        r.map_err(op_status)
    }

    /// A file's bytes are read and written through its streams: a client that was given none (it opened with neither READ nor WRITE) has nothing to read by message either.
    fn by_stream(&mut self, node: NodeId) -> bool {
        matches!(self.fs.kind(node), Ok(Kind::File))
    }

    /// What the reply of an open of a file carries (STR17): a duplicate of the file's lender, a File of its VMO with READ if the connection has READ and WRITE if it has WRITE (and MAP, INSPECT,
    /// DUPLICATE and TRANSFER), from which the client makes its stream in its own job. A file has a read lender and a write lender, made at the first open of their kind and kept while a connection
    /// is counted at them: an open makes no object once the lender exists, only one `handle_duplicate`.
    fn open_data(
        &mut self,
        _ext: &Ext,
        node: NodeId,
        rights: u32,
        _append: bool,
    ) -> Result<Option<(u64, Lent)>, i32> {
        let (read, write) = (rights & pr::READ != 0, rights & pr::WRITE != 0);
        if !read && !write {
            return Ok(None);
        }
        let len = match (self.fs.kind(node), self.fs.size(node)) {
            (Ok(Kind::File), Ok(len)) => len,
            (Err(e), _) | (_, Err(e)) => return Err(fstat(e, 0)),
            _ => return Ok(None),
        };
        let d = self.dup_lender(node, len, read, write)?;
        Ok(Some((d, if write { Lent::Write } else { Lent::Read })))
    }

    fn unlend(&mut self, node: NodeId, lent: Lent) {
        self.unlend_node(node, lent);
    }

    fn read(
        &mut self,
        _ext: &mut Ext,
        _node: NodeId,
        _offset: u64,
        _len: usize,
        _out: &mut falloc::FVec<u8>,
    ) -> Result<(), i32> {
        // (a file's bytes go through its streams: the file server answers NOT_SUPPORTED for `by_stream` before it comes here)
        Err(Status::NotSupported.code())
    }

    fn write(&mut self, _node: NodeId, _offset: u64, _data: &[u8]) -> Result<usize, i32> {
        Err(Status::NotSupported.code())
    }

    /// `fsync` of one file: its dirty pages are written (every record of its grants), then the volume is committed. A failing writeback is the answer (`NO_SPACE` for a full disk).
    fn sync(&mut self, node: NodeId) -> Result<(), i32> {
        // (waits for the disk, and is not run twice)
        if !self.fs.device_mut().commit_point() {
            return Err(status::IO_ERROR);
        }
        // (the sync of a file is that file's pages and the commit; the sync of a directory, the root's included, is the volume's: every file that may be dirty, `Sync` of the protocol)
        let wb = if matches!(self.fs.kind(node), Ok(Kind::File)) {
            self.flush_file(node, true)
        } else {
            self.flush()
        };
        match self.fs.commit() {
            Ok(()) => {
                if wb == 0 && self.failing.is_empty() && self.grants.dirty_files() == 0 {
                    self.dirty_since = None;
                }
                if wb == 0 {
                    Ok(())
                } else {
                    Err(wb)
                }
            }
            Err(e) => {
                self.dirty_since = Some(sys::clock_get());
                Err(fstat(e, 0))
            }
        }
    }

    /// `MakeRoom` (STR10, OD451; S4-SPEC section 7 as amended 2026-12-21 (second)): the writer was refused for the budget or is at its job's limit, and asks for its pages to be written back. The request joins the
    /// queue of `doofs::grants` (behind the held faults that came first) and is answered when room is made: the pass writes a record each turn of the loop and the others are served between records.
    /// **Why this cannot deadlock** (the caller waits in a `channel_call`, which lends its priority to this thread): see `doofs::grants`; here, the reply is parked and nothing of this thread waits for the client.
    fn make_room(
        &mut self,
        node: NodeId,
        rq: fileserver::Req,
        txid: u32,
        offset: u64,
        length: u64,
        why: u16,
    ) -> Result<fileserver::Room, i32> {
        // (waits for the disk, and is not run twice)
        if !self.fs.device_mut().commit_point() {
            return Err(status::IO_ERROR);
        }
        let nothing = fileserver::Room::Now(file::room::Answer {
            allowed: length,
            written: 0,
        });
        if !self.cache.has(node) {
            // (no page of this file was ever held: nothing of it is waiting)
            return Ok(nothing);
        }
        self.stamp();
        let wall = self.wall();
        // (the place to keep the reply, before the request is queued)
        self.rooms.reserve(1).map_err(no_memory)?;
        self.next_room += 1;
        let tag = self.next_room;
        let at = (offset != file::room::AT_END).then_some(offset);
        let why = if why == file::room::QUOTA {
            Why::Quota
        } else {
            Why::Budget
        };
        let queued = self.grants.make_room(
            &mut self.kernel,
            &mut self.cache,
            &mut self.fs,
            wall,
            tag,
            node,
            (at, length),
            why,
        );
        if let Err(e) = queued {
            return room_result(Err(e)).map(fileserver::Room::Now);
        }
        if self.grants.wants_writeback() && !self.pass {
            self.begin_pass();
        }
        // (answered at once if nothing was waiting or room was there; else the reply is kept)
        match self.grants.done_for(tag) {
            Some(d) => room_result(d.result).map(fileserver::Room::Now),
            None => {
                let _ = self.rooms.insert_reserved(tag, (rq, txid));
                Ok(fileserver::Room::Later)
            }
        }
    }

    fn exec_makes_file(&mut self, node: NodeId) -> bool {
        matches!(self.fs.kind(node), Ok(Kind::File))
    }

    fn exec_files(&mut self, node: NodeId) -> u32 {
        self.holders_of(node, |i| i.exec_out)
    }

    fn writers(&mut self, node: NodeId) -> u32 {
        self.holders_of(node, |i| i.write_out)
    }

    fn take_let_go(&mut self) -> Option<NodeId> {
        self.let_go.pop()
    }

    fn get_vmo(
        &mut self,
        node: NodeId,
        conn_rights: u32,
        lent: Lent,
        exec: bool,
    ) -> Result<(u64, u64), i32> {
        // A regular file has a VMO; a directory or a symlink has no bytes to map. The File is a duplicate of the connection's own lender, so that `GETVMO` costs no object (STR20).
        match self.fs.kind(node) {
            Ok(Kind::File) => {}
            Err(e) => return Err(fstat(e, 0)),
            _ => return Err(status::BAD_REQUEST),
        }
        let write = match lent {
            Lent::None => return Err(Status::AccessDenied.code()),
            Lent::Read => false,
            Lent::Write => true,
        };
        if exec {
            let (len, _) = self.figures_of(node)?;
            return Ok((self.exec_file(node, len)?, len));
        }
        let l = self
            .kernel
            .lenders
            .get(&node)
            .and_then(|ls| ls.handle(write).copied())
            .ok_or(Status::BadState.code())?;
        let (len, _) = self.figures_of(node)?;
        let rights = Self::lender_rights(true, write && conn_rights & pr::WRITE != 0);
        let d = sys::handle_duplicate(l, rights);
        if d.status != 0 {
            return Err(d.status);
        }
        Ok((d.a1 as u64, len))
    }

    fn attr_set(&mut self, node: NodeId, ty: u8, name: &[u8], value: &[u8]) -> Result<(), i32> {
        let Some(ty) = AttrType::from_code(ty) else {
            return Err(status::BAD_VALUE);
        };
        Volume::changed(self);
        self.after_writeback(|s| s.fs.attr_set(node, name, ty, value), name.len())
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
        self.after_writeback(|s| s.fs.attr_remove(node, name), name.len())
    }

    fn attr_list(
        &mut self,
        node: NodeId,
        after: &[u8],
        visit: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<(), i32> {
        self.fs
            .attr_visit(node, (!after.is_empty()).then_some(after), visit)
            .map_err(|e| fstat(e, 0))
    }

    fn make_index(&mut self, ty: u8, name: &[u8]) -> Result<(), i32> {
        let Some(ty) = AttrType::from_code(ty) else {
            return Err(status::BAD_VALUE);
        };
        Volume::changed(self);
        // (the figures of the files that are dirty come first, so that the index is made over what the files are)
        self.take_figures();
        self.after_writeback(|s| s.fs.make_index(name, ty), name.len())
    }

    fn query(
        &mut self,
        node: NodeId,
        q: &file::Query<'_>,
        reply: &mut fileserver::QueryReply,
    ) -> Result<(), i32> {
        let term = match q.term {
            file::QueryTerm::Eq(v) => Term::Eq(v),
            file::QueryTerm::Range { lo, hi } => Term::Range { lo, hi },
        };
        let max = usize::try_from(q.max).unwrap_or(usize::MAX);
        // (a query by size or time sees the files that are dirty as they are now)
        self.take_figures();
        struct Into<'a>(&'a mut fileserver::QueryReply);
        impl HitSink for Into<'_> {
            fn hit(&mut self, id: u64, key: &[u8], path: &[u8]) -> bool {
                self.0.hit(key, id, path)
            }
        }
        let end = self
            .fs
            .query_visit(
                node,
                q.index,
                &term,
                q.after,
                max,
                &mut self.query_path,
                &mut Into(reply),
            )
            .map_err(|e| fstat(e, 0))?;
        reply.finish(end.resume(), end.more)
    }
}

/// What the volume has from the start and keeps: the page cache's copy buffers and the buffer a query builds paths in.
fn startup_room(v: &mut Volume) -> Result<(), NoMemory> {
    v.cache.reserve_buffers()?;
    v.query_path.try_resize(file::MAX_IO, 0)
}

/// Why the volume could not be had, in words.
fn said(what: &str, e: impl core::fmt::Debug) -> FString {
    let mut s = FString::new();
    // (with no memory for it the code alone says it)
    let _ = try_format!(&mut s, "{what}: {e:?}");
    s
}

#[no_mangle]
pub fn app_main() -> i32 {
    // (OD395: the pager's priority ceiling, first thing, before anything is read. No job of a launch caps below 21 (a session's is 31, the launcher's programs' 20 is below
    // them; `volmgr` and `devmgr` start this server and `blkd` in the session's jobs), so a refusal is a fault of the setup: the server says so, on the console whatever `QUIET` says, and stops)
    if let Err(st) = sys::raise_to_pager_ceiling() {
        rt::println!(
            "fsd: exit {EXIT_NO_CEILING}: thread_set_sched(0, {}, 0) refused (status {st}): a page-in would wait behind busy programs",
            sys::PAGER_CEILING
        );
        return EXIT_NO_CEILING;
    }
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
    let (mut readonly, mut sub): (bool, Option<&[u8]>) = (false, None);
    for a in env.startup.args.iter().skip(1) {
        if a.as_slice() == b"ro" {
            readonly = true;
        } else if let Some(p) = a.strip_prefix(b"sub=") {
            sub = Some(p);
        }
    }
    let Some(dev) = BlkDevice::open_in_loop(blk_ch) else {
        why!(4, "the block device did not answer");
    };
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
        Err(e) => why!(5, said("mount", e)),
    };
    let fs = match Fs::open(vol, limits) {
        Ok(f) => f,
        Err(e) => why!(6, said("open", e)),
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
    // (the driver rings the channel's own bit: an edge, which nothing lowers)
    if sys::port_bind_flags(port, blk_ch, DOORBELL, BLK_KEY, rt::abi::port_flags::EDGE).status != 0
        || sys::port_bind(port, blk_ch, rt::abi::signals::PEER_CLOSED, BLK_GONE_KEY).status != 0
    {
        return 7;
    }
    let mut volume = Volume {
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
            vmos: FMap::new(),
            lenders: FMap::new(),
        },
        // (a tenth of the machine's memory may be dirty or promised for this volume: STR10)
        grants: Grants::new(
            env.var(b"DIRTY_PAGES")
                .and_then(|v| core::str::from_utf8(v).ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(machine.ram_pages / DIRTY_BUDGET_RAM_DIV),
        ),
        pass: false,
        failing: FSet::new(),
        last_error: 0,
        dirty_since: None,
        clock,
        wall_offset: 0,
        wall_set: false,
        leak_said: false,
        rooms: FMap::new(),
        next_room: 0,
        holds: 0,
        unfreed: FVec::new(),
        unmade: Unmade::new(),
        query_path: FVec::new(),
        next_wall_sync: 0,
        memd: None,
        base: ROOT,
        let_go: FVec::new(),
        allowed: if readonly {
            pr::READ | pr::ENUMERATE | pr::EXECUTE
        } else {
            pr::ALL
        },
    };
    startup_room(&mut volume).or_abort("the volume's buffers");
    volume
        .grants
        .set_lazy(env.var(b"LAZY_WRITEBACK") == Some(&b"1"[..]));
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
        let Ok(comps) = rt::paths::components(path) else {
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
                server.srv.backend.memd = Some(Memd::new(key, sys::clock_get()));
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
    // (`GRANT_COUNT_EXIT=1`, a test setting: the exit code is the number of GRANT requests this server answered, which a test reads to bound them; a notice of an unused grant is not one)
    if env.var(b"GRANT_COUNT_EXIT") == Some(&b"1"[..]) && code == 0 {
        return i32::try_from(server.srv.backend.grants.stats().requests).unwrap_or(i32::MAX);
    }
    code
}
