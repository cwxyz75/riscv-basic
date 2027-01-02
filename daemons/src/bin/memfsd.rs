//! The memory filesystem server (S4c, S4-SPEC section 7): speaks the file protocol over channels,
//! one connection per open node, on top of the pure `memfs` crate. The boot image supplies
//! `/bin`, `/etc` and `/home` (read-only, backed by the image VMO); `/tmp` is the one writable
//! directory. A file of `/tmp` is a VMO of its own (T16: `memfs::PagedStore`); the boot image's files are children of the image's VMO (`image_lender`). What a client gets of a file, on
//! `Open`, `Clone` and `GetVmo`, is a duplicate of a **lender**, a File of the file's VMO that the server keeps for as long as a connection needs it (STR17): the client makes its own
//! stream from it, in its own job. Single-threaded: one port, every connection bound.
//!
//! **The loader service** (DL1, role `LoaderService`): a second service channel on which `/lib`'s files are served to dynamic programs by name
//! (`proto::ldsvc`, `fileserver::Server::add_loader`).
#![no_std]
#![no_main]

use core::ops::Bound;
use falloc::{FMap, FSet, FVec, NoMemory, OrAbort, Reserved};
use fileserver::{Backend, Kind, Lent};
use memfs::{AttrType, Error, Limits, NodeId, PagedStore, StoreError, Vmos, ROOT};
use proto::file::{self, rights as pr, status};
use proto::startup::Role;
use rt::abi::rights::{FileRights, Rights, VmoRights};
use rt::abi::status::Status;
use rt::println;
use rt::service::{self, Core, Req, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::Limits as Limits2;

/// The server's total pool (R-SPEC.md, OD84): none of its own in any field (QDEF2, OD409). What the server keeps for a client is charged to the
/// client's account as held bytes and admitted only if the heap can grow (`NO_MEMORY` otherwise), so the server's memory is the bound, and a client's own
/// account (a profile's quota share, or none) the limit of that client. The files' bytes have no limit of the root account's own (QDEF1): memfs's own
/// limits (`memfs::Limits`, IOL7) are the one ceiling on all files together.
const POOL: Limits2 = Limits2::NONE;
/// The rights of a lender (a File of a file's VMO) and of every duplicate of it that a read-only connection gets: read and map it, pass it on, and read its size (`object_get_info`'s FILE topic,
/// AC5). A connection that may write gets WRITE too (Q-PXM Q3), so a shared writable mapping is possible. A File never has COMMIT, RESIZE or WAIT (STR20): a client cannot take the file's
/// pages or change its size, memfsd does that with its own handle, on `SetSize` (T326, OD241).
const FILE_VMO_RIGHTS: u32 = Rights::READ.0
    | VmoRights::MAP.bits()
    | Rights::DUPLICATE.0
    | Rights::TRANSFER.0
    | Rights::INSPECT.0;

/// The keys of the port that are not a connection's: the pager's request channel, and (with a node's number in the low bits) the last holder of a /tmp file's
/// VMO going (`NO_HOLDERS` on the maker's handle), and of the copy made for a boot-image file's streams.
const PAGER_KEY: u64 = 1 << 63;
/// What each lender the server makes for a file is charged to the file's account (`Fs::set_hold_cost`, STR17), until the file's next NO_HOLDERS: the kernel counts objects, and a client
/// that keeps the duplicate of a lender keeps its object alive after the server has closed its own handle, so a loop of opens that keep the duplicate and close the connection would
/// make an object of the server's job for each, unseen. The charge bounds that loop by the account of the file.
const LENDER_COST: usize = 1024;
const NOHOLD_KEY: u64 = 1 << 63 | 1 << 62;
/// The key of a socket node's handle, bound for PEER_CLOSED when the node goes with its owner (`MKSOCK` with `WITH_OWNER`, SKT6): the node's number in the low 32 bits and
/// the node's tag (a number of the server's own, so that a report that is queued when its node goes cannot be taken for the report of the node made after it, in the same
/// slot) in the 29 above.
const SOCK_KEY: u64 = 1 << 63 | 1 << 61;
const SOCK_TAG_MASK: u64 = (1 << 29) - 1;
/// The rights of the duplicate `CONNSOCK` answers (and of what `MKSOCK` is tried with): the connector writes, waits, inspects, signals the owner's end, and passes the handle on (a connected
/// datagram socket is itself passed).
const CONNSOCK_RIGHTS: u32 = Rights::WRITE.0
    | Rights::WAIT.0
    | Rights::INSPECT.0
    | Rights::SIGNAL_PEER.0
    | Rights::TRANSFER.0
    | Rights::DUPLICATE.0;
const KEY_NODE: u64 = u32::MAX as u64;

/// Files in VMOs (T16): the kernel calls behind `memfs::Vmos`. The pager is the one that grants the files' growth (STR2), and the port hears the last holder of a
/// file leave.
struct SysVmos {
    pager: u64,
    port: u64,
}

/// (STR24: every refusal of the kernel is `NoMemory` to the store. The one that was `Busy`, a cut under a mapping, is no more: a cut is refused (BAD_STATE) only for a stranger's mapping of the VMO itself, which nobody is handed for a file, and memfs relies on the kernel's cut taking the pages of a VMO a File was made from: memfsd makes the lender, a File, in the open that makes the VMO)
fn store_status(_status: i32) -> StoreError {
    StoreError::NoMemory
}

impl Vmos for SysVmos {
    type Vmo = u64;

    fn create(&mut self, bytes: usize, len: usize) -> Result<u64, StoreError> {
        // (a RESERVE VMO: nothing is charged until its pages are committed, and then to memfsd's job: OD212, the server pays)
        let r = sys::vmo_create_bytes(
            bytes as u64,
            0,
            rt::abi::vmo_flags::RESIZABLE | rt::abi::vmo_flags::RESERVE,
        );
        if r.status != 0 {
            return Err(StoreError::NoMemory);
        }
        let v = r.a1 as u64;
        // (STR18: a VMO is made with `bytes` of content, and the file's length is its content size from its creation: a shrink of a VMO nothing has written, which moves a number)
        if len != bytes {
            let c = sys::vmo_set_content_size(v, len as u64);
            if c.status != 0 {
                sys::handle_close(v);
                return Err(store_status(c.status));
            }
        }
        Ok(v)
    }

    fn size(&self, v: &u64) -> usize {
        sys::vmo_size(*v).a1
    }

    fn set_size(&mut self, v: &u64, bytes: usize) -> Result<(), StoreError> {
        let r = sys::vmo_set_size(*v, bytes as u64);
        if r.status != 0 {
            return Err(store_status(r.status));
        }
        Ok(())
    }

    fn commit(&mut self, v: &u64, offset: usize, len: usize) -> Result<(), StoreError> {
        // (the call takes at most 1024 pages at a time and skips pages already committed; a slice that fails commits nothing, and the earlier
        // slices stay: what the caller does about that is its own: `PagedStore`'s growth decommits what it committed and puts the size back)
        let mut at = offset;
        let end = offset + len;
        while at < end {
            let n = (end - at).min(1024 * 4096);
            let r = sys::vmo_commit(*v, at as u64, n as u64);
            if r.status != 0 {
                return Err(StoreError::NoMemory);
            }
            at += n;
        }
        Ok(())
    }

    fn decommit(&mut self, v: &u64, offset: usize, len: usize) -> Result<(), StoreError> {
        let r = sys::vmo_decommit(*v, offset as u64, len as u64);
        if r.status != 0 {
            return Err(store_status(r.status));
        }
        Ok(())
    }

    fn read(&self, v: &u64, offset: usize, out: &mut [u8]) -> Result<(), StoreError> {
        if out.is_empty() {
            return Ok(());
        }
        let r = sys::vmo_read(*v, offset as u64, out.as_mut_ptr(), out.len());
        if r.status != 0 {
            return Err(StoreError::NoMemory);
        }
        Ok(())
    }

    fn write(&mut self, v: &u64, offset: usize, data: &[u8]) -> Result<(), StoreError> {
        let r = sys::vmo_write(*v, offset as u64, data.as_ptr(), data.len());
        if r.status != 0 {
            return Err(StoreError::NoMemory);
        }
        Ok(())
    }

    fn close(&mut self, v: u64) {
        sys::handle_close(v);
    }

    fn attach_stream(&mut self, v: &u64, key: u64) -> Result<(), StoreError> {
        // (STR18: the content size is the file's length from the VMO's creation, and every resize says the new one: the grants are all this step asks of the kernel)
        let r = sys::pager_attach_grants(self.pager, *v, key);
        if r.status != 0 {
            return Err(store_status(r.status));
        }
        Ok(())
    }

    fn claim_stream(&mut self, v: &mut u64, key: u64) -> Result<(), StoreError> {
        // (STR15: a size claims nothing; STR18: a claim makes the file's record if the VMO has none. The file's maker is a new object that is claimed explicitly, and it has WAIT: the level NO_HOLDERS is on its handle. Nothing is replaced until every step has
        // succeeded, and the grants stay the VMO's, so a refusal here leaves the file as it was and the next open claims again)
        let m = sys::vmo_create_maker(*v, 0);
        if m.status != 0 {
            return Err(store_status(m.status));
        }
        let maker = m.a1 as u64;
        // (the level is up while nobody holds the file: the first report is that, and the oneshot is armed again at every open)
        let b = sys::port_bind_flags(
            self.port,
            maker,
            rt::abi::signals::NO_HOLDERS,
            NOHOLD_KEY | key,
            rt::abi::port_flags::ONESHOT,
        );
        if b.status != 0 {
            sys::handle_close(maker);
            return Err(StoreError::NoMemory);
        }
        // (the maker is the server's handle to the file from here on, and the handle it was made from goes)
        let old = core::mem::replace(v, maker);
        sys::handle_close(old);
        Ok(())
    }

    fn set_content_size(&mut self, v: &u64, len: usize) -> Result<(), StoreError> {
        let r = sys::vmo_set_content_size(*v, len as u64);
        if r.status != 0 {
            return Err(store_status(r.status));
        }
        Ok(())
    }
}

type Fs = memfs::Fs<PagedStore<SysVmos>>;

/// A reply the client has no room for is kept this long (ticks) before the connection is dropped.
const HOLD_TIMEOUT: u64 = 30_000;

/// What a connection keeps for the backend: who pays for the file bytes this connection's requests create (T294): the owner of its account, held while
/// the connection lives. An `Account` request makes a new one under it (with the `c` of the request, or none of its own), so one client cannot fill the file
/// memory the others need and a write past the limit is answered `QUOTA`. (A file is charged to the owner that made it, so the limit binds the files an
/// account creates, until that account is gone: they then pass to the nearest living one above, OD198.)
#[derive(Clone, Copy)]
struct Ext {
    owner: memfs::OwnerId,
}

type FConn = fileserver::Conn<NodeId, Ext>;

/// The tree and its data, behind the file protocol's handler (`fileserver`).
struct Tree {
    fs: Fs,
    image_vmo: u64,
    /// The read lender of each boot-image file a client has opened or asked for (STR17, T307): a File over a read-only child of the image at the file's exact length, made at the first open and kept (an image file has
    /// no NO_HOLDERS to wait for, so one lender for good, and no more than the number of image files: the bound of what a client can make the server spend on them). It is that
    /// file's bytes only, so a client allowed to read one file learns nothing of another.
    image_lenders: FMap<NodeId, u64>,
    /// The files whose last holder has gone and the handler has not asked about ([`Backend::take_let_go`]).
    let_go: FVec<NodeId>,
    /// The pager of the /tmp files' growth and its request channel (the port's `PAGER_KEY`), and the port.
    pager: u64,
    requests: u64,
    port: u64,
    /// The /tmp files somebody outside holds (a stream, a mapping, a view): each holds a reference to its node, so a file whose last name is gone keeps its VMO and its
    /// pager key meaningful while a writer may ask for a grant. Taken off, with the file's unused grant revoked, when the last holder goes.
    held: FSet<NodeId>,
    /// The held /tmp files whose connection has closed since the last refusal for want of room: the only files whose last holder may have gone with the report
    /// of it (NO_HOLDERS) not yet taken, so a refusal looks at these, once each, and at no other file. (A subset of `held`, with room kept for all of it,
    /// so that a connection's close, which adds to it, allocates nothing.)
    closing: FMap<NodeId, ()>,
    /// What `stat` says is the volume (`st_dev`): the koid of this server's pager, which no other object of the boot shares and which is the same for every client.
    volume: u64,
    /// The tag the next watched socket node gets.
    sock_tag: u64,
    /// What the tree's `leaked` count was when last said.
    leaked: u64,
}

struct Server {
    srv: fileserver::Server<Tree, Core<FConn>>,
}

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
        Error::NoAttr => status::NO_ATTR,
        Error::NoIndex => status::NO_INDEX,
        Error::BadValue => status::BAD_VALUE,
        Error::BadTarget => status::BAD_TARGET,
    }
}

/// The status a refused grant fails the write with: the kernel takes only its own codes (not the file protocol's), and the C library says `EDQUOT` for the quota's and
/// `EFBIG` for the largest file's, as it did for the protocol's status of the same refusals.
fn grant_status(e: Error) -> i32 {
    match e {
        Error::Quota => Status::Quota.code(),
        Error::TooBig => Status::TooBig.code(),
        Error::NoMemory => Status::NoMemory.code(),
        Error::ReadOnly => Status::AccessDenied.code(),
        _ => Status::BadState.code(),
    }
}

fn no_memory(_: falloc::NoMemory) -> i32 {
    Status::NoMemory.code()
}

fn kind_of(k: memfs::Kind) -> Kind {
    match k {
        memfs::Kind::Dir => Kind::Dir,
        memfs::Kind::Symlink => Kind::Symlink,
        memfs::Kind::Socket => Kind::Socket,
        // (a boot-image file is a file to a client)
        _ => Kind::File,
    }
}

impl Service for Server {
    type Conn = FConn;

    fn core(&mut self) -> &mut Core<FConn> {
        &mut self.srv.link
    }

    fn request(&mut self, rq: Req, msg: &[u8], handles: &[u64]) {
        // (the runtime reads at most one handle: more is a protocol violation it has already ended)
        let rq = fileserver::Req {
            key: rq.key,
            rid: rq.rid,
        };
        self.srv.request(rq, msg, handles.first().copied());
    }

    fn closed(&mut self, conn: FConn) {
        self.srv.closed(conn);
        // (a connection that was the last to hold a directory frees the sockets in it: their handles are closed now, not at the next request)
        self.srv.close_dead_sockets();
    }

    fn other_event(&mut self, key: u64, _observed: u32) {
        let t = &mut self.srv.backend;
        if key == PAGER_KEY {
            t.page_requests();
        } else if key & (1 << 62) != 0 {
            t.no_holders((key & KEY_NODE) as NodeId);
        } else if key & SOCK_KEY == SOCK_KEY {
            // (the owner of a socket node has gone: the node goes, as on Unix a socket's path stays but here the name was bound to the owner's life; its handle is closed after)
            t.owner_gone((key & KEY_NODE) as NodeId, (key >> 32) & SOCK_TAG_MASK);
            self.srv.close_dead_sockets();
        }
        // (a file let go here returns what its exec Files were charged)
        self.srv.sweep_let_go();
    }
}

impl Backend for Tree {
    type Node = NodeId;
    type Ext = Ext;
    type Wait = ();

    fn start_request(&mut self, ext: &Ext) {
        // (what this request creates belongs to the connection's owner)
        self.fs.set_actor(ext.owner);
    }

    fn child_ext(&mut self, parent: &Ext, account_file_bytes: Option<u32>) -> Result<Ext, i32> {
        match account_file_bytes {
            None => {
                self.fs.owner_hold(parent.owner);
                Ok(Ext {
                    owner: parent.owner,
                })
            }
            Some(file_bytes) => {
                // (the account's file bytes: an owner of its own under this connection's)
                let cap = if file_bytes == u32::MAX {
                    0
                } else {
                    file_bytes as usize
                };
                match self.fs.owner_open(parent.owner, cap) {
                    Ok(owner) => Ok(Ext { owner }),
                    // (the owner table could not grow: the heap's refusal is NO_MEMORY, not a full account, OD409 (7); QDEF2)
                    Err(e) => Err(err_status(e, 0)),
                }
            }
        }
    }

    fn drop_ext(&mut self, ext: Ext) {
        self.fs.owner_release(ext.owner);
    }

    fn conn_added(&mut self, node: NodeId) -> Result<(), i32> {
        self.fs.retain(node).map_err(|e| err_status(e, 0))
    }

    fn conn_unadded(&mut self, node: NodeId) {
        self.fs.release(node);
    }

    fn conn_closed(&mut self, conn: FConn) {
        // (the lender's count falls first: the lender is closed at its last connection, and the node is looked at for NO_HOLDERS after)
        self.unlend(conn.node, conn.lent);
        self.note_closing(conn.node);
        self.fs.release(conn.node);
        self.fs.owner_release(conn.ext.owner);
        // (a directory that was to be freed with entries in it is kept and counted: the tree never makes one)
        if self.fs.leaked() != self.leaked {
            self.leaked = self.fs.leaked();
            println!(
                "memfsd: {} non-empty directories kept, not freed",
                self.leaked
            );
        }
    }

    fn kind(&mut self, node: NodeId) -> Result<Kind, i32> {
        self.fs
            .kind(node)
            .map(kind_of)
            .map_err(|e| err_status(e, 0))
    }

    fn lookup(&mut self, dir: NodeId, name: &[u8]) -> Result<NodeId, i32> {
        self.fs
            .lookup(dir, name)
            .map_err(|e| err_status(e, name.len()))
    }

    fn walk(&mut self, root: NodeId, comps: &[&[u8]]) -> Result<NodeId, i32> {
        self.fs.walk(root, comps).map_err(|e| err_status(e, 0))
    }

    fn read_link(&mut self, node: NodeId, out: &mut FVec<u8>) -> Result<(), i32> {
        let t = self.fs.read_link(node).map_err(|e| err_status(e, 0))?;
        out.try_extend_from_slice(t).map_err(no_memory)
    }

    fn create_file(&mut self, dir: NodeId, name: &[u8]) -> Result<NodeId, i32> {
        self.fs
            .create_file(dir, name)
            .map_err(|e| err_status(e, name.len()))
    }

    fn mkdir(&mut self, dir: NodeId, name: &[u8]) -> Result<(), i32> {
        self.fs
            .mkdir(dir, name)
            .map(|_| ())
            .map_err(|e| err_status(e, name.len()))
    }

    fn unlink(&mut self, dir: NodeId, name: &[u8]) -> Result<(), i32> {
        self.fs
            .unlink(dir, name)
            .map_err(|e| err_status(e, name.len()))
    }

    fn rename(
        &mut self,
        _root: NodeId,
        from: NodeId,
        from_name: &[u8],
        to: NodeId,
        to_name: &[u8],
        exclusive: bool,
    ) -> Result<(), i32> {
        // EXCLUSIVE: the target name must be free (an existing one answers EXISTS and nothing moves)
        let r = if exclusive {
            self.fs.rename_noreplace(from, from_name, to, to_name)
        } else {
            self.fs.rename(from, from_name, to, to_name)
        };
        r.map_err(|e| err_status(e, to_name.len().max(from_name.len())))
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
            .map_err(|e| err_status(e, name.len()))
    }

    fn mksock(
        &mut self,
        dir: NodeId,
        name: &[u8],
        mode: u32,
        ty: u8,
        with_owner: bool,
        handle: u64,
    ) -> Result<(), i32> {
        // (the handle is tried as `CONNSOCK` will use it, so that a handle that cannot be passed on is refused here and not at the first connect)
        let probe = self.dup(handle, CONNSOCK_RIGHTS)?;
        sys::handle_close(probe);
        // (a socket's end is a channel or a socket: another object with the rights is not what a connect is to be given)
        match sys::handle_basic(handle) {
            Ok(b)
                if b.kind == rt::abi::info::kind::CHANNEL
                    || b.kind == rt::abi::info::kind::SOCKET => {}
            _ => return Err(status::BAD_REQUEST),
        }
        let tag = with_owner.then(|| {
            self.sock_tag = self.sock_tag.wrapping_add(1) & SOCK_TAG_MASK;
            self.sock_tag
        });
        let id = self
            .fs
            .mksock(dir, name, mode, ty, handle, tag)
            .map_err(|e| err_status(e, name.len()))?;
        if let Some(tag) = tag {
            // (PEER_CLOSED stays up once it is: the report comes at once for an owner that has gone already; one report is all there is, so a removal that failed cannot make the port report again and again)
            let b = sys::port_bind_flags(
                self.port,
                handle,
                rt::abi::signals::PEER_CLOSED,
                SOCK_KEY | tag << 32 | u64::from(id),
                rt::abi::port_flags::ONESHOT,
            );
            if b.status != 0 {
                // (the node is taken out again without the handle going to the queue: it stays the caller's)
                let _ = self.fs.unmake_sock(id);
                return Err(b.status);
            }
        }
        Ok(())
    }

    fn connsock(&mut self, node: NodeId) -> Result<(u8, u64), i32> {
        let (ty, h) = self.fs.socket_of(node).map_err(|e| match e {
            // (anything else that is not a socket is a bad request: the library says what a connect to it is)
            Error::Invalid => status::BAD_REQUEST,
            e => err_status(e, 0),
        })?;
        Ok((ty, self.dup(h, CONNSOCK_RIGHTS)?))
    }

    fn dead_handle(&mut self) -> Option<u64> {
        self.fs.take_dead_handle()
    }

    fn is_readonly(&mut self, node: NodeId) -> Result<bool, i32> {
        self.fs.is_readonly(node).map_err(|e| err_status(e, 0))
    }

    fn read_dir(
        &mut self,
        dir: NodeId,
        cookie: Option<&[u8]>,
        max: usize,
        visit: &mut dyn FnMut(&[u8], Kind, u64) -> bool,
    ) -> Result<(), i32> {
        // (the names are borrowed from the tree: a listing allocates only its reply, as a stat does, so a server whose heap is full still answers it)
        let mut going = true;
        self.fs
            .read_dir_visit_ids(dir, cookie, max, |name, k, id| {
                going = going && visit(name, kind_of(k), u64::from(id) + 1);
                Ok(())
            })
            .map_err(|e| err_status(e, 0))
    }

    /// What `STAT` says about `id`: the kind, size, time and the advisory POSIX attributes (USER-VIEW-SPEC section 6). The
    /// programs and shared libraries of the boot image (`/bin/*` and `/lib/*`, read-only image files that cannot carry attributes) are executable by
    /// default: a loader maps a library's text from a File with EXECUTE (DL1).
    fn stat(&mut self, id: NodeId) -> Result<file::StatInfo, i32> {
        let e = |e| err_status(e, 0);
        // (what the streams wrote: the size and the time are the file's object's)
        self.sync(id);
        let kind = self.fs.kind(id).map_err(e)?;
        let attr = |name: &[u8]| self.fs.attr_get(id, name).ok().map(|(_, v)| v);
        let mut mode = file::attr_u32(attr(file::ATTR_POSIX_MODE));
        if mode == file::ABSENT && kind == memfs::Kind::Image {
            let runs = [&b"bin"[..], b"lib"].iter().any(|d| {
                self.fs
                    .lookup(ROOT, d)
                    .is_ok_and(|dir| self.fs.parent(id) == Ok(dir))
            });
            mode = if runs { 0o755 } else { 0o644 };
        }
        Ok(file::StatInfo {
            kind: fileserver::kind_byte(kind_of(kind)),
            size: self.fs.size(id).map_err(e)?,
            mtime: self.fs.mtime(id).map_err(e)?,
            mode,
            uid: file::attr_u32(attr(file::ATTR_POSIX_UID)),
            gid: file::attr_u32(attr(file::ATTR_POSIX_GID)),
            ino: u64::from(id) + 1,
            dev: self.volume,
        })
    }

    fn node_id(&mut self, node: NodeId) -> u64 {
        // (one more than the tree's number: the root's is 0, and a file id of 0 means "none" to a client)
        u64::from(node) + 1
    }

    fn size(&mut self, node: NodeId) -> Result<u64, i32> {
        self.sync(node);
        self.fs.size(node).map_err(|e| err_status(e, 0))
    }

    fn set_size(&mut self, node: NodeId, size: u64) -> Result<(), i32> {
        // (the length the streams made is the file's: a cut keeps what is before it, a growth zeros from there)
        self.sync(node);
        let mut taken = 0;
        let r = loop {
            match self.fs.set_size(node, size) {
                Err(Error::Quota) if self.make_room(node, &mut taken) => {}
                other => break other.map_err(|e| err_status(e, 0)),
            }
        };
        // (the VMO's limit follows the length up and stays where it was on the way down: bring it back to what the tree charges for)
        if r.is_ok() {
            self.revoke(node);
        }
        self.sync(node);
        r
    }

    fn by_stream(&mut self, node: NodeId) -> bool {
        matches!(
            self.fs.kind(node),
            Ok(memfs::Kind::File | memfs::Kind::Image)
        )
    }

    /// What the reply of an open of a file carries (STR17): a duplicate of the file's lender, a File of its VMO with READ if the connection has READ and WRITE if it has WRITE (and
    /// MAP, INSPECT, DUPLICATE and TRANSFER), from which the client makes its stream in its own job. A /tmp file has a read lender and a write lender, made at the first open of their kind and kept
    /// while a connection is counted at them; a boot-image file has one read lender, over a child of the image (`image_lender`), kept for good. The server makes no object for an open once the
    /// lender exists: one `handle_duplicate`.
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
        match self.fs.kind(node).map_err(|e| err_status(e, 0))? {
            memfs::Kind::File => {
                let d = self.dup_tmp_lender(node, read, write)?;
                Ok(Some((d, if write { Lent::Write } else { Lent::Read })))
            }
            memfs::Kind::Image => {
                // (a file of the boot image is read only whatever the connection says, and no connection is counted: its lender is kept)
                let l = self.image_lender(node)?;
                let d = self.dup(l, Self::lender_rights(read, false))?;
                Ok(Some((d, Lent::None)))
            }
            _ => Ok(None),
        }
    }

    fn unlend(&mut self, node: NodeId, lent: Lent) {
        let write = match lent {
            Lent::None => return,
            Lent::Read => false,
            Lent::Write => true,
        };
        let gone = self
            .fs
            .file_record_mut(node)
            .and_then(|f| f.lenders_mut().unlend(write));
        if let Some(h) = gone {
            // (a client that still holds a duplicate keeps the File alive: the file stays held, and its writer counted, until the client lets go)
            sys::handle_close(h);
            self.note_closing(node);
        }
    }

    fn read(
        &mut self,
        _ext: &mut Ext,
        node: NodeId,
        offset: u64,
        len: usize,
        out: &mut FVec<u8>,
    ) -> Result<(), i32> {
        match self.fs.kind(node) {
            Ok(memfs::Kind::Image) => {
                let (off, total) = self.fs.image_extent(node).unwrap_or((0, 0));
                let start = offset.min(total);
                let n = (total - start).min(len as u64) as usize;
                let at = out.len();
                out.try_reserve_exact(n).map_err(no_memory)?;
                out.try_resize(at + n, 0).map_err(no_memory)?;
                if n > 0 {
                    let r = sys::vmo_read(self.image_vmo, off + start, out[at..].as_mut_ptr(), n);
                    if r.status != 0 {
                        return Err(r.status);
                    }
                }
                Ok(())
            }
            Ok(_) => {
                let data = self
                    .fs
                    .read(node, offset, len)
                    .map_err(|e| err_status(e, 0))?;
                out.try_extend_from_slice(&data).map_err(no_memory)
            }
            Err(e) => Err(err_status(e, 0)),
        }
    }

    fn write(&mut self, node: NodeId, offset: u64, data: &[u8]) -> Result<usize, i32> {
        self.fs
            .write(node, offset, data)
            .map_err(|e| err_status(e, 0))
    }

    fn exec_makes_file(&mut self, node: NodeId) -> bool {
        // (an image file's exec form duplicates its lender: nothing is made)
        matches!(self.fs.kind(node), Ok(memfs::Kind::File))
    }

    fn exec_files(&mut self, node: NodeId) -> u32 {
        self.vmo_of(node).map_or(0, exec_out)
    }

    fn writers(&mut self, node: NodeId) -> u32 {
        self.vmo_of(node).map_or(0, write_out)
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
        // The File's rights: WRITE only on a connection that may write (Q-PXM Q3), and never with EXECUTE. A file of the boot image is read-only whatever the connection says.
        let write = conn_rights & pr::WRITE == pr::WRITE;
        match self.fs.kind(node) {
            Ok(memfs::Kind::Image) => {
                let (_, len) = self.fs.image_extent(node).unwrap_or((0, 0));
                // (STR20: what a client holds of a file's VMO is a File, whatever backs it: the lender of the file's copy, which `GETVMO` duplicates and no object is made)
                let l = self.image_lender(node)?;
                let x = if exec { FileRights::EXECUTE.bits() } else { 0 };
                let d = self.dup(l, Self::lender_rights(true, false) | x)?;
                Ok((d, len))
            }
            Ok(memfs::Kind::File) => {
                // A connection that holds no lender (it was made without READ or WRITE) has nothing to duplicate.
                let kind = match lent {
                    Lent::None => return Err(Status::AccessDenied.code()),
                    Lent::Read => false,
                    Lent::Write => true,
                };
                // A file in memory is its own VMO (T16): shared at the first request, kept while the file lives, so what a mapping shows, `read` and `write` are one thing (the
                // file is pinned, charged at least a chunk, from here). The server's handle is the only one with COMMIT.
                self.file_stream_vmo(node)?;
                let mut taken = 0;
                let len = loop {
                    match self.fs.share_file(node, |st, file, len| {
                        st.share(file, len).map(|_| len as u64)
                    }) {
                        Err(Error::Quota) if self.make_room(node, &mut taken) => {}
                        other => break other.map_err(|e| err_status(e, 0))?,
                    }
                };
                if exec {
                    return Ok((self.exec_file(node)?, len));
                }
                // (a duplicate of the connection's own lender, not a new File: the lender counts as a holder from its making, so the file's unused grant goes back when the last
                // holder leaves, and `GETVMO` costs the server no object)
                let l = self
                    .fs
                    .file_record(node)
                    .and_then(|f| f.lenders().handle(kind).copied())
                    .ok_or(Status::BadState.code())?;
                let d = self.dup(l, Self::lender_rights(true, write))?;
                Ok((d, len))
            }
            // a directory or a symlink has no bytes to map
            Ok(_) => Err(status::BAD_REQUEST),
            Err(e) => Err(err_status(e, 0)),
        }
    }

    // (the advisory POSIX attributes: `chmod`, `chown` and their descriptor forms; the files of /tmp can carry them. Indexes and queries
    // are fsd's: here they answer NOT_SUPPORTED, as the protocol says of a server without them.)
    fn attr_set(&mut self, node: NodeId, ty: u8, name: &[u8], value: &[u8]) -> Result<(), i32> {
        let Some(ty) = AttrType::from_code(ty) else {
            return Err(status::BAD_VALUE);
        };
        self.fs
            .attr_set(node, name, ty, value)
            .map_err(|e| err_status(e, name.len()))
    }

    fn attr_get(&mut self, node: NodeId, name: &[u8], out: &mut FVec<u8>) -> Result<u8, i32> {
        let (ty, v) = self
            .fs
            .attr_get(node, name)
            .map_err(|e| err_status(e, name.len()))?;
        out.try_extend_from_slice(v).map_err(no_memory)?;
        Ok(ty as u8)
    }

    fn attr_remove(&mut self, node: NodeId, name: &[u8]) -> Result<(), i32> {
        self.fs
            .attr_remove(node, name)
            .map_err(|e| err_status(e, name.len()))
    }
}

/// The kernel's count of what can run the bytes of VMO `v` (Files with EXECUTE and executable mappings).
fn exec_out(v: u64) -> u32 {
    holders(v).map_or(u32::MAX, |i| u32::try_from(i.exec_out).unwrap_or(u32::MAX))
}

/// The kernel's count of what can write the bytes of VMO `v` (Files and streams with WRITE and writable mappings).
fn write_out(v: u64) -> u32 {
    holders(v).map_or(u32::MAX, |i| u32::try_from(i.write_out).unwrap_or(u32::MAX))
}

fn holders(v: u64) -> Option<rt::abi::info::VmoInfo> {
    let mut buf = [0u8; rt::abi::info::VmoInfo::BYTES];
    (sys::object_get_info(v, rt::abi::info::VMO, &mut buf).status == 0)
        .then(|| rt::abi::info::VmoInfo::from_bytes(&buf))
}

fn page(n: usize) -> usize {
    n.div_ceil(4096) * 4096
}

impl Tree {
    /// Hear again of the last holder of the file or copy under `key` going (the binding is oneshot: it is armed again when something was made from the VMO, and
    /// reports at once if the level is up).
    fn rearm(&mut self, key: u64) {
        let _ = sys::port_rearm(self.port, key);
    }

    /// The account whose file `node` is pays for the lenders the server has made for it since its last NO_HOLDERS (`made`, and `extra` more, a lender about to be made): each at
    /// `LENDER_COST`. The charge is the file's account's and not the opener's (the server holds no job of a client's, and a lender is the server's one object per kind of
    /// open, not one per open); a refusal is the opener's, a plain failure, and changes nothing.
    fn charge_lenders(&mut self, node: NodeId, extra: usize) -> Result<(), i32> {
        let mut taken = 0;
        loop {
            // (read afresh: making room may let go of other files, and of this one if nobody holds it)
            let made = self
                .fs
                .file_record(node)
                .map_or(0, |f| f.lenders().made() as usize);
            match self.fs.set_hold_cost(node, (made + extra) * LENDER_COST) {
                Err(Error::Quota) if self.make_room(node, &mut taken) => {}
                other => return other.map_err(|e| err_status(e, 0)),
            }
        }
    }

    /// The rights of a duplicate of a lender for a connection: READ if it reads, WRITE if it writes and the lender is the write lender, and always MAP, INSPECT, DUPLICATE and
    /// TRANSFER (never COMMIT, RESIZE or WAIT: a File has none).
    fn lender_rights(read: bool, write: bool) -> u32 {
        let base = FILE_VMO_RIGHTS & !Rights::READ.0;
        base | (u32::from(read) * Rights::READ.0) | (u32::from(write) * Rights::WRITE.0)
    }

    /// A duplicate of lender `l` with `rights`: the handle the client is answered. The only call an open makes once the lender exists.
    fn dup(&mut self, l: u64, rights: u32) -> Result<u64, i32> {
        let d = sys::handle_duplicate(l, rights);
        if d.status != 0 {
            return Err(d.status);
        }
        Ok(d.a1 as u64)
    }

    /// The duplicate an open of /tmp file `node` is answered, and the connection's count at its lender (the write lender if the connection writes, else the read lender), made if
    /// the file has none of that kind. Nothing is counted if any step fails.
    fn dup_tmp_lender(&mut self, node: NodeId, read: bool, write: bool) -> Result<u64, i32> {
        let maker = self.file_stream_vmo(node)?;
        let existing = self
            .fs
            .file_record(node)
            .and_then(|f| f.lenders().handle(write).copied());
        let (l, fresh) = match existing {
            Some(l) => (l, false),
            None => (self.make_lender(node, maker, write)?, true),
        };
        match self.dup(l, Self::lender_rights(read, write)) {
            Ok(d) => {
                if let Some(f) = self.fs.file_record_mut(node) {
                    f.lenders_mut().lend(write);
                }
                Ok(d)
            }
            Err(e) => {
                if fresh {
                    // (a lender nobody was counted at is taken back whole, and its charge with it)
                    let h = self
                        .fs
                        .file_record_mut(node)
                        .and_then(|f| f.lenders_mut().drop_unused(write));
                    if let Some(h) = h {
                        sys::handle_close(h);
                    }
                    let _ = self.charge_lenders(node, 0);
                    self.rearm(NOHOLD_KEY | u64::from(node));
                }
                Err(e)
            }
        }
    }

    /// Make the lender of kind `write` of /tmp file `node` from its maker: a File with the rights of a connection of that kind, charged to the file's account until the next
    /// NO_HOLDERS, and the node held from here (a lender is a holder outside the server, so the kernel's `outside` is at least 1 while it lives and NO_HOLDERS cannot rise). The write
    /// lender counts in `write_out` from its making until it and every duplicate of it are gone, so a writer is counted from the moment the server answered the open.
    fn make_lender(&mut self, node: NodeId, maker: u64, write: bool) -> Result<u64, i32> {
        // (the charge first: making room for it may let go of this very file if nobody holds it, and the hold is taken after)
        self.charge_lenders(node, 1)?;
        let undo = |t: &mut Tree| {
            let _ = t.charge_lenders(node, 0);
        };
        if let Err(e) = self.hold(node) {
            undo(self);
            return Err(e);
        }
        let v = sys::file_create(maker, u64::from(Self::lender_rights(true, write)), 0);
        // (the binding is oneshot: armed again now that something was made from the VMO, and quiet while the lender lives)
        self.rearm(NOHOLD_KEY | u64::from(node));
        if v.status != 0 {
            undo(self);
            return Err(v.status);
        }
        let h = v.a1 as u64;
        match self.fs.file_record_mut(node) {
            Some(f) => f.lenders_mut().put(write, h),
            None => {
                sys::handle_close(h);
                undo(self);
                return Err(status::BAD_REQUEST);
            }
        }
        Ok(h)
    }

    /// The File the exec form of `GETVMO` answers for /tmp file `node`: one of its own for each request (the server keeps no handle to it, so that the kernel's
    /// `exec_out` of the file counts only what clients hold and map). The node is held from here, as for a lender.
    fn exec_file(&mut self, node: NodeId) -> Result<u64, i32> {
        let maker = self.file_stream_vmo(node)?;
        self.hold(node)?;
        let v = sys::file_create(maker, u64::from(Self::exec_rights()), 0);
        // (the binding is oneshot: armed again now that something was made from the VMO, and quiet while it lives)
        self.rearm(NOHOLD_KEY | u64::from(node));
        if v.status != 0 {
            return Err(v.status);
        }
        Ok(v.a1 as u64)
    }

    /// READ, MAP, EXECUTE, INSPECT, DUPLICATE and TRANSFER: never WRITE.
    fn exec_rights() -> u32 {
        Self::lender_rights(true, false) | FileRights::EXECUTE.bits()
    }

    /// The read lender of boot-image file `node` (STR19): a File over a private child of the image's VMO at the file's **exact** length, made at the first open and kept. Nothing is copied
    /// (the child shares the image's pages and is charged none), and its content size is the length (STR18), so a stream a client makes from a duplicate of the lender, or from the File
    /// `GETVMO` answers, ends at the file's last byte. What a client can see is the child's whole last page: a mapping and `vmo_read` show the bytes past the file, which are the image's
    /// zero padding (`proto::bootimg` starts every file on a page and zeros the rest of its last page; `init`, `sessiond` and `authd` check it). An empty file is a page of its own with
    /// content size 0. The one map of an image file's lender is `image_lenders`: `GETVMO` and the stream share it.
    fn image_lender(&mut self, node: NodeId) -> Result<u64, i32> {
        if let Some(&l) = self.image_lenders.get(&node) {
            return Ok(l);
        }
        self.image_lenders.reserve(1).map_err(no_memory)?;
        let (off, len) = self.fs.image_extent(node).unwrap_or((0, 0));
        let made = if len == 0 {
            let m = sys::vmo_create(1);
            if m.status == 0 {
                // (a page of its own, whose content size is 0: set on this handle, which has RESIZE, before the File narrows what a client gets)
                let c = sys::vmo_set_content_size(m.a1 as u64, 0);
                if c.status != 0 {
                    sys::handle_close(m.a1 as u64);
                    return Err(c.status);
                }
            }
            m
        } else {
            sys::vmo_create_child(self.image_vmo, off, len, 0, rt::abi::child_flags::PRIVATE)
        };
        if made.status != 0 {
            return Err(made.status);
        }
        let child = made.a1 as u64;
        // (EXECUTE for the exec form, if the image's handle gave the child it (DL3); every plain duplicate narrows it away. An image file is never written, so
        // its lender may count as an executor for as long as the server lives)
        let x =
            sys::handle_basic(child).map_or(0, |b| b.rights as u32 & FileRights::EXECUTE.bits());
        let v = sys::file_create(child, u64::from(Self::lender_rights(true, false) | x), 0);
        // (the File holds the child: the server's own handle to it is of no more use)
        sys::handle_close(child);
        if v.status != 0 {
            return Err(v.status);
        }
        // (room was made above: this cannot refuse)
        self.image_lenders
            .insert_reserved(node, v.a1 as u64)
            .reserved();
        Ok(v.a1 as u64)
    }

    fn hold(&mut self, node: NodeId) -> Result<(), i32> {
        if self.held.contains(&node) {
            return Ok(());
        }
        self.held.reserve(1).map_err(no_memory)?;
        self.closing
            .fit_for(self.held.len() + 1)
            .map_err(no_memory)?;
        self.fs.retain(node).map_err(|e| err_status(e, 0))?;
        // (room was made above: this cannot refuse)
        let _ = self.held.insert_reserved(node);
        Ok(())
    }

    /// The server's handle to the VMO of /tmp file `node`, if it has one that streams are made over.
    fn vmo_of(&self, node: NodeId) -> Option<u64> {
        let f = self.fs.file_record(node)?;
        if !f.is_streamed() {
            return None;
        }
        self.fs.store().vmo(f).copied()
    }

    /// Take the size and the time of the file from its VMO (its content size and the time of its last change): what the streams did that the tree has not seen.
    fn sync(&mut self, node: NodeId) {
        let Some(v) = self.vmo_of(node) else {
            return;
        };
        let mut buf = [0u8; rt::abi::info::VmoInfo::BYTES];
        if sys::object_get_info(v, rt::abi::info::VMO, &mut buf).status != 0 {
            return;
        }
        let i = rt::abi::info::VmoInfo::from_bytes(&buf);
        self.fs.observe(node, i.content_size as usize);
        if i.modified_ns != 0 {
            self.fs.set_mtime(node, i.modified_ns);
        }
    }

    /// The limit of the growth of the VMO `v` as the kernel has it (the VMO topic's `limit`, STR18), `None` if the kernel refused.
    fn limit_of(v: u64) -> Option<u64> {
        let mut buf = [0u8; rt::abi::info::VmoInfo::BYTES];
        if sys::object_get_info(v, rt::abi::info::VMO, &mut buf).status != 0 {
            return None;
        }
        Some(rt::abi::info::VmoInfo::from_bytes(&buf).limit)
    }

    /// Take back what the writers of /tmp file `node` were allowed and have not used: the range from the file's end (to a page) to the top of the address space is revoked, so the VMO's limit
    /// goes down to its content size (to a page) and the account is given the rest back. `pager_revoke` answers the bytes taken back (STR18: one meaning for every file); the limit that is left
    /// is read from the VMO topic. `false` if the file has no such VMO or the kernel refused.
    fn revoke(&mut self, node: NodeId) -> bool {
        let Some(v) = self.vmo_of(node) else {
            return false;
        };
        self.sync(node);
        let Some((len, _)) = self.fs.file_extent(node) else {
            return false;
        };
        let from = page(len) as u64;
        let r = sys::pager_revoke(self.pager, v, from, rt::abi::user::TOP - from);
        if r.status != 0 {
            return false;
        }
        let Some(limit) = Self::limit_of(v) else {
            return false;
        };
        self.fs.set_grant(node, limit as usize);
        true
    }

    /// The VMO of /tmp file `node` that streams are made over, made if the file has none: with its content size, and the growth of it granted by this server.
    fn file_stream_vmo(&mut self, node: NodeId) -> Result<u64, i32> {
        self.sync(node);
        self.fs
            .open_file(node, |st, file, len| {
                st.open_stream(file, len, u64::from(node)).copied()
            })
            .map_err(|e| err_status(e, 0))
    }

    /// The requests the kernel has written on the pager's channel (a bounded batch per wake-up: what is left reports again): a stream write past a file's limit
    /// asks for a grant.
    fn page_requests(&mut self) {
        for _ in 0..16 {
            let mut b = [0u8; rt::abi::pager::REQUEST_BYTES];
            let r = sys::channel_read(
                self.requests,
                b.as_mut_ptr(),
                b.len(),
                core::ptr::null_mut(),
                0,
            );
            if r.status != 0 || r.a1 as usize != b.len() {
                break;
            }
            let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
            // (T394: the look-again notice is no request: memfsd revokes nothing and answers nothing)
            if rt::abi::pager::asks_for_grant(w(3), w(4)) {
                self.grant_request(w(0), w(1), w(2));
            }
        }
    }

    /// A GRANT request: file `key` may grow over `length` bytes from its limit `offset`. The tree decides (`memfs::Fs::grant`: the checks a write made, for the
    /// end it needs or a step more); a refusal for want of room takes the unused grant of the account's other files, one at a time, and asks again; what is
    /// still refused fails the write with the status the old `WRITE` answered.
    fn grant_request(&mut self, key: u64, offset: u64, length: u64) {
        let Ok(node) = NodeId::try_from(key) else {
            return;
        };
        let Some(v) = self.vmo_of(node) else {
            return;
        };
        self.sync(node);
        let mut taken = 0;
        let r = loop {
            match self.fs.grant(node, offset, length) {
                Err(Error::Quota) if self.make_room(node, &mut taken) => {}
                other => break other,
            }
        };
        let done = match r {
            Ok(limit) if (limit as u64) > offset => {
                // (the limit now, not the one the request was made at: a revoke since (a neighbour's refused request took this file's spare, or a truncate)
                // lowered it, and a grant must leave no gap; the VMO topic says what the limit is, STR18)
                let at = Self::limit_of(v).map_or(offset, |l| l.min(offset));
                let g = sys::pager_grant(self.pager, v, at, limit as u64 - at);
                if g.status == 0 {
                    return;
                }
                g.status
            }
            Ok(_) => Status::BadState.code(),
            Err(e) => grant_status(e),
        };
        let _ = sys::pager_fail_grant(self.pager, v, offset, length, done);
    }

    /// A refusal of `node` for want of room: free what can be freed, once. First the files nobody holds any more whose report has not been taken yet (their bytes
    /// and grants are the account's again), then the unused grant of one other file of the account or those above it. `false` if there is nothing more to take (or
    /// `taken` has passed the number of files a tree can have), and the refusal stands.
    fn make_room(&mut self, node: NodeId, taken: &mut u32) -> bool {
        if *taken >= 1 << 20 {
            return false;
        }
        if self.reap_closing() {
            return true;
        }
        let Some(victim) = self.fs.spare_victim(node) else {
            return false;
        };
        *taken += 1;
        if !self.revoke(victim) {
            // (a file whose VMO cannot be reached has no spare to give: the tree forgets it)
            self.fs.set_grant(victim, 0);
        }
        true
    }

    /// The owner's end of the socket node `node`'s channel is gone (PEER_CLOSED on the handle bound under `tag`): the node is removed, and its handle closed after. A report
    /// for a node that has gone, or been made again since under another tag, is not a report of this one.
    fn owner_gone(&mut self, node: NodeId, tag: u64) {
        if self.fs.socket_tag(node) == Some(tag) {
            let _ = self.fs.remove_socket(node);
        }
    }

    /// The last holder of the VMO of /tmp file `node` has gone (or a report that the level was up, which a stream made since has taken down): the file's unused
    /// grant goes back, and the node is let go.
    fn no_holders(&mut self, node: NodeId) {
        if !self.held.contains(&node) {
            return;
        }
        let Some(v) = self.vmo_of(node) else {
            return;
        };
        let mut buf = [0u8; rt::abi::info::VmoInfo::BYTES];
        if sys::object_get_info(v, rt::abi::info::VMO, &mut buf).status == 0
            && rt::abi::info::VmoInfo::from_bytes(&buf).outside != 0
        {
            self.rearm(NOHOLD_KEY | u64::from(node));
            return;
        }
        self.revoke(node);
        // (every lender is gone: the kernel's level says nobody holds the file, and the server's handles were closed with their last connection)
        if let Some(f) = self.fs.file_record_mut(node) {
            f.lenders_mut().reset_made();
        }
        let _ = self.fs.set_hold_cost(node, 0);
        self.closing.remove(&node);
        self.held.remove(&node);
        self.closing.lower_for(self.held.len());
        self.fs.release(node);
        // (no room to note it: the charges of its exec Files are trimmed at the next refusal)
        let _ = self.let_go.try_push(node);
    }

    /// A connection to `node` has ended: if the file is held, its last holder may be gone. Allocates nothing (`hold` made the room).
    fn note_closing(&mut self, node: NodeId) {
        if self.held.contains(&node) {
            self.closing.insert_reserved(node, ()).map(drop).reserved();
        }
    }

    /// Let go of the /tmp files whose connection closed since the last time and that nobody outside holds any more, whether or not the report of the last holder
    /// going has been taken (the memory worker settles it a little after the close): a refusal for want of room looks here first, so that what a client closed
    /// and removed is the account's again by the time it is refused. Each file is looked at once for each close of a connection to it, and no other is. `true` if
    /// one was let go. Allocates nothing.
    fn reap_closing(&mut self) -> bool {
        let mut any = false;
        // (a file that something outside still holds stays on the list, for the refusal after its last holder goes before the report of it is taken; these are the files
        // closed while held, no others. The walk is by key, so that the list may change under it)
        let mut next = self.closing.keys().next().copied();
        while let Some(n) = next {
            next = self
                .closing
                .range_from(Bound::Excluded(&n))
                .next()
                .map(|(k, _)| *k);
            let unheld = self.vmo_of(n).is_some_and(|v| {
                let mut buf = [0u8; rt::abi::info::VmoInfo::BYTES];
                sys::object_get_info(v, rt::abi::info::VMO, &mut buf).status == 0
                    && rt::abi::info::VmoInfo::from_bytes(&buf).outside == 0
            });
            if unheld && self.held.contains(&n) {
                self.no_holders(n);
                any = true;
            }
        }
        any
    }
}

/// The image names a session's root is built from, and where each appears: `home_src` (a directory of the image, `home` by
/// default) is `/home`; the image's `homes/` (every user's own directory) and `etc/profiles/` (the profiles) are never part of
/// a session's root, so no session can reach another's home or read the profiles (USER-VIEW-SPEC section 10, step UV5).
fn session_name(name: &[u8], home_src: &[u8]) -> Option<FVec<u8>> {
    let under =
        |dir: &[u8]| name.len() > dir.len() && name.starts_with(dir) && name[dir.len()] == b'/';
    // the session's own home first (it may be a directory below `homes/`)
    if home_src != b"home" && under(home_src) {
        let mut at_home = copy(b"home");
        at_home
            .try_extend_from_slice(&name[home_src.len()..])
            .or_abort("a name of the boot image");
        return Some(at_home);
    }
    if under(b"homes") || under(b"etc/profiles") {
        return None;
    }
    if home_src != b"home" && under(b"home") {
        return None;
    }
    Some(copy(name))
}

/// A copy of `bytes`, for startup only (no client has been served: a heap that cannot hold it ends the server).
fn copy(bytes: &[u8]) -> FVec<u8> {
    FVec::try_from_slice(bytes).or_abort("a copy of a name")
}

/// What a startup call on the tree answered: `None` for a refusal of the tree (a bad image), an abort for want of memory.
fn started<T>(r: Result<T, Error>) -> Option<T> {
    match r {
        Err(Error::NoMemory) => Err(NoMemory).or_abort("the tree of the boot image"),
        other => other.ok(),
    }
}

fn build_tree(fs: &mut Fs, entries: &[proto::bootimg::Entry], home_src: &[u8]) -> Option<()> {
    started(fs.mkdir(ROOT, b"tmp"))?;
    // `/run`: the session's directory for what programs bind (SKT6, OD434), writable like `/tmp`
    started(fs.mkdir(ROOT, b"run"))?;
    // `/home` exists even when the profile's home has nothing in it
    match fs.mkdir(ROOT, b"home") {
        Err(Error::Exists) => {}
        other => drop(started(other)?),
    }
    for e in entries {
        let Some(name) = session_name(e.name, home_src) else {
            continue;
        };
        let mut comps = file::split_path(&name).ok()?;
        // `tmp` and `run` are the writable directories and are made above: an image name may not use them
        if comps
            .clone()
            .next()
            .is_some_and(|c| c == b"tmp" || c == b"run")
        {
            return None;
        }
        let last = comps.next_back()?;
        let mut at = ROOT;
        for c in comps {
            at = match fs.lookup(at, c) {
                Ok(id) => id,
                Err(Error::NotFound) => started(fs.mkdir(at, c))?,
                Err(_) => return None,
            };
        }
        started(fs.add_image_file(at, last, u64::from(e.offset), u64::from(e.size)))?;
    }
    // The skeleton (USER-VIEW-SPEC section 7, UV2): the directories a session's namespace hangs things on, empty here (`/dev`,
    // `/mnt` and `/svc` are mount points other servers are bound over in a program's table; `/lib`, `/include` and `/share`
    // wait for what is installed), and `/usr`, a real directory of compatibility links to the real ones (ported software
    // hardcodes `/usr/bin/env`, `/usr/lib`, ...; nothing is installed under it).
    for name in [&b"dev"[..], b"mnt", b"svc", b"lib", b"include", b"share"] {
        match fs.mkdir(ROOT, name) {
            Err(Error::Exists) => {}
            other => drop(started(other)?),
        }
    }
    let usr = started(fs.mkdir(ROOT, b"usr"))?;
    for (name, target) in [
        (&b"bin"[..], &b"../bin"[..]),
        (b"lib", b"../lib"),
        (b"include", b"../include"),
        (b"share", b"../share"),
    ] {
        started(fs.symlink(usr, name, target, ROOT))?;
    }
    // Everything that came from the boot image is read-only; so is the root (no new top-level
    // names); `/tmp` stays writable.
    fn lock(fs: &mut Fs, dir: NodeId) {
        let Some(names) = started(fs.read_dir(dir, None, usize::MAX)) else {
            return;
        };
        for (name, k) in &names {
            if let Ok(id) = fs.lookup(dir, name) {
                if !(*name == b"tmp" || *name == b"run") || dir != ROOT {
                    if *k == memfs::Kind::Dir {
                        lock(fs, id);
                    }
                    let _ = fs.set_readonly(id);
                }
            }
        }
    }
    lock(fs, ROOT);
    let _ = fs.set_readonly(ROOT);
    Some(())
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let (Some(root_ch), Some(image_vmo)) =
        (env.handle(Role::ServiceFs), env.handle(Role::BootImage))
    else {
        return 3;
    };
    // Only the table is needed to build the tree.
    let Some(table) = rt::spawn::boot_entries(image_vmo) else {
        return 5;
    };
    let Some(entries) = table.entries() else {
        return 5;
    };
    // tmpfs's ceilings (OD410): half of the machine's RAM for data, and half of its pages for nodes (the heap and the server's job refuse
    // first if the files have used the memory). The size of the machine is read once, here.
    let Ok(machine) = sys::machine() else {
        return 8;
    };
    let mut limits = Limits::for_ram(machine.ram_pages);
    // (test settings, as fsd's `CACHE_PAGES`: the suite starts the server with the small figures its quota tests pin; a boot sets none)
    let setting = |name: &[u8], to: &mut usize| {
        if let Some(v) = env
            .var(name)
            .and_then(|v| core::str::from_utf8(v).ok())
            .and_then(|v| v.parse::<usize>().ok())
        {
            *to = v;
        }
    };
    setting(b"TMP_NODES", &mut limits.max_nodes);
    setting(b"TMP_BYTES", &mut limits.max_bytes);
    setting(b"TMP_FILE", &mut limits.max_file);
    setting(b"TMP_META", &mut limits.max_meta);
    // the pager that grants the files' growth (STR2), and the port: both before the files, since a file's VMO names them
    let p = sys::port_create();
    if p.status != 0 {
        return 7;
    }
    let pg = sys::pager_create();
    if pg.status != 0 {
        return 7;
    }
    let (pager, requests) = (pg.a1 as u64, pg.a2 as u64);
    let mut fs = Fs::with_store(
        limits,
        PagedStore::new(SysVmos {
            pager,
            port: p.a1 as u64,
        }),
    )
    .or_abort("the tree's root");
    // the whole pool is the root owner's room, in the whole chunks the server holds (OD197)
    fs.set_held_limit(POOL.file_bytes as usize);
    // the profile's home: a directory of the image that is `/home` in this session (default `home`)
    let home_src = copy(env.var(b"HOME_SRC").unwrap_or(b"home"));
    if build_tree(&mut fs, &entries, &home_src).is_none() {
        return 6;
    }
    let core = Core::new(
        p.a1 as u64,
        POOL,
        file::MAX_MESSAGE,
        1,
        HOLD_TIMEOUT,
        rt::service::Frame::File,
    );
    let mut server = Server {
        srv: fileserver::Server::new(
            Tree {
                fs,
                image_vmo,
                image_lenders: FMap::new(),
                let_go: FVec::new(),
                pager,
                requests,
                port: p.a1 as u64,
                held: FSet::new(),
                closing: FMap::new(),
                volume: sys::koids(pager).a1 as u64,
                sock_tag: 0,
                leaked: 0,
            },
            core,
        ),
    };
    server.srv.seed_locks(sys::clock_ns());
    // The service channel is the root directory connection with every right (it holds the root owner, as every connection holds its own).
    server.srv.backend.fs.owner_hold(memfs::ROOT_OWNER);
    if server
        .srv
        .add_conn(
            svc::ROOT,
            root_ch,
            ROOT,
            pr::ALL,
            true,
            Ext {
                owner: memfs::ROOT_OWNER,
            },
        )
        .is_err()
    {
        return 9;
    }
    // DL1: the loader service over `/lib`, for the launcher (and, through its `Clone`s, for each dynamic program): the exec form of the libraries, and nothing
    // else of the tree
    if let Some(loader) = env.handle(Role::LoaderService) {
        let Ok(lib) = server.srv.backend.fs.lookup(ROOT, b"lib") else {
            return 6; // (the skeleton makes `lib`: a memfsd without it is broken)
        };
        server.srv.backend.fs.owner_hold(memfs::ROOT_OWNER);
        let ext = Ext {
            owner: memfs::ROOT_OWNER,
        };
        if server.srv.add_loader(svc::ROOT, loader, lib, ext).is_err() {
            return 9;
        }
    }
    if sys::port_bind(
        p.a1 as u64,
        requests,
        rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
        PAGER_KEY,
    )
    .status
        != 0
    {
        return 7;
    }
    service::run(&mut server)
}
