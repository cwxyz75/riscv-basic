//! The memory filesystem server (S4c, S4-SPEC section 7): speaks the file protocol over channels,
//! one connection per open node, on top of the pure `memfs` crate. The boot image supplies
//! `/bin`, `/etc` and `/home` (read-only, backed by the image VMO); `/tmp` is the one writable
//! directory. A file of `/tmp` is a VMO of its own (T16: `memfs::PagedStore`, `GetVmo` hands out the file itself); the boot image's files are
//! read-only children of the image's VMO. Single-threaded: one port, every connection bound.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use memfs::{AttrType, Error, Kind, Limits, NodeId, PagedStore, StoreError, Vmos, ROOT};
use proto::file::{self, flags, op, rights as pr, status};
use proto::startup::Role;
use rt::abi::rights::{Rights, VmoRights};
use rt::abi::status::Status;
use rt::service::{self, Core, Req, Sent, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::Limits as Limits2;

/// The server's total pool (R-SPEC.md, OD84): none of its own in any field (QDEF2, OD409). What the server keeps for a client is charged to the
/// client's account as held bytes and admitted only if the heap can grow (`NO_MEMORY` otherwise), so the server's memory is the bound, and a client's own
/// account (a profile's quota share, or none) the limit of that client. The files' bytes have no limit of the root account's own (QDEF1): memfs's own
/// limits (`memfs::Limits`, IOL7) are the one ceiling on all files together.
const POOL: Limits2 = Limits2::NONE;
/// The rights of a boot-image file's VMO, and of every handle to it memfsd hands out: read and map it, pass it on.
const FILE_VMO_RIGHTS: u32 = Rights::READ.0
    | VmoRights::MAP.bits()
    | Rights::DUPLICATE.0
    | Rights::TRANSFER.0
    | Rights::INSPECT.0; // (the VMO's size, which a mapper reads: `object_get_info`'s VMO topic, AC5)
/// The rights of the handle a client gets to a file's VMO from a connection that may write it (Q-PXM Q3): the read-only rights and WRITE, so a
/// shared writable mapping is possible. Never COMMIT (a commit spends memfsd's job's pages) and never RESIZE (T326, OD241: the client cannot take the
/// file's pages with `vmo_decommit` or change its size with `vmo_set_size`; memfsd does that with its own handle, on `SetSize`).
const FILE_VMO_RIGHTS_WRITE: u32 = FILE_VMO_RIGHTS | Rights::WRITE.0;

/// Files in VMOs (T16): the kernel calls behind `memfs::Vmos`.
struct SysVmos;

fn store_status(status: i32) -> StoreError {
    if status == Status::BadState.code() {
        StoreError::Busy
    } else {
        StoreError::NoMemory
    }
}

impl Vmos for SysVmos {
    type Vmo = u64;

    fn create(&mut self, bytes: usize) -> Result<u64, StoreError> {
        // (a RESERVE VMO: nothing is charged until its pages are committed, and then to memfsd's job: OD212, the server pays)
        let r = sys::vmo_create_bytes(
            bytes as u64,
            0,
            rt::abi::vmo_flags::RESIZABLE | rt::abi::vmo_flags::RESERVE,
        );
        if r.status != 0 {
            return Err(StoreError::NoMemory);
        }
        Ok(r.a1 as u64)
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
}

type Fs = memfs::Fs<PagedStore<SysVmos>>;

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

/// The reply of a listing: the entries that fit `max` bytes, built in the one buffer the reply is (a single reservation: the one allocation a listing makes,
/// as a stat makes one), or no memory.
fn entries_reply(
    txid: u32,
    entries: &[file::DirEntry],
    max: usize,
) -> Result<falloc::FVec<u8>, falloc::NoMemory> {
    let (mut size, mut fit) = (0usize, 0usize);
    for e in entries {
        if size + 3 + e.name.len() > max {
            break;
        }
        size += 3 + e.name.len();
        fit += 1;
    }
    let mut out: falloc::FVec<u8> = falloc::FVec::new();
    out.try_reserve_exact(file::REPLY_HEADER + size)?;
    out.try_resize(file::REPLY_HEADER, 0)?;
    file::encode_entries_into(&mut out, &entries[..fit], max)?;
    out[0..4].copy_from_slice(&txid.to_le_bytes());
    out[4..8].copy_from_slice(&0i32.to_le_bytes());
    out[8..16].copy_from_slice(&(fit as u64).to_le_bytes());
    out[16..20].copy_from_slice(&(size as u32).to_le_bytes());
    Ok(out)
}

struct Conn {
    node: NodeId,
    rights: u32,
    is_dir: bool,
    /// Who pays for the file bytes this connection's requests create (T294): the owner of its account, held while the connection lives. An
    /// `Account` request makes a new one under it (with the `c` of the request, or none of its own), so one client cannot fill the file memory the others need
    /// and a write past the limit is answered `QUOTA`. (A file is charged to the owner that made it, so the limit binds the files an account creates, until that account is gone: they then pass to the nearest living one above, OD198.)
    owner: memfs::OwnerId,
}

struct Server {
    fs: Fs,
    core: Core<Conn>,
    image_vmo: u64,
    /// The VMO of each boot-image file a client has asked for (T307, T29): (node, handle), made on the first `GETVMO` of the file and duplicated
    /// for every later one. Each is that file's pages only (a read-only PRIVATE child of the image, which starts every file on a page and pads it
    /// with zeros), so a client allowed to read one file learns nothing of another. They are memfsd's (OD212: the creator pays), and cost it no
    /// pages: a child made from a handle without WRITE is not charged its size (OD213 (9)), only its record.
    file_vmos: Vec<(NodeId, u64)>,
    /// A walk met a symlink: (components consumed, target text) for the reply (`status::SYMLINK`).
    link_stop: Option<(usize, Vec<u8>)>,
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
        // a shrink under a client's mapping of the file (V4): refused, as NT refuses to truncate a file with a mapped view
        Error::Busy => Status::BadState.code(),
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
        // (the runtime reads at most one handle: more is a protocol violation it has already ended)
        self.handle_request(rq, msg, handles.first().copied());
    }

    fn closed(&mut self, conn: Conn) {
        self.fs.release(conn.node);
        self.fs.owner_release(conn.owner);
    }
}

impl Server {
    /// Does walking `comps` from `node` meet a symlink? (See `fsd`: a link in the middle always stops the walk, the last
    /// component only if `follow_last`; the client follows, never the server.)
    fn link_on_path(&mut self, node: NodeId, comps: &[&[u8]], follow_last: bool) -> bool {
        let mut at = node;
        for (i, c) in comps.iter().enumerate() {
            let Ok(id) = self.fs.lookup(at, c) else {
                return false;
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

    fn send_status(&mut self, rq: Req, txid: u32, st: i32) {
        if st == status::SYMLINK {
            if let Some((consumed, target)) = self.link_stop.take() {
                return self.send(rq, txid, st, consumed as u64, &target, None);
            }
        }
        self.send(rq, txid, st, 0, &[], None);
    }

    /// Start serving `ch` as a connection to `node` in `account`. `None` if the runtime refuses
    /// it (not a channel end we may read and write, both ends of one channel, the pool is full): nothing
    /// changes then, and the handle is still the caller's to close.
    fn add_conn(
        &mut self,
        account: svc::AccountId,
        owner: memfs::OwnerId,
        ch: u64,
        node: NodeId,
        rights: u32,
        is_dir: bool,
    ) -> Result<u64, svc::Refuse> {
        let key = self.core.try_add_conn(
            ch,
            account,
            Conn {
                node,
                rights,
                is_dir,
                owner,
            },
        )?;
        let _ = self.fs.retain(node);
        self.fs.owner_hold(owner);
        Ok(key)
    }

    /// End a connection and release what it held.
    fn close_conn(&mut self, key: u64) {
        self.core.close_conn(key);
        self.release_closed();
    }

    fn release_closed(&mut self) {
        while let Some(c) = self.core.pop_closed() {
            self.fs.release(c.node);
            self.fs.owner_release(c.owner);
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
        let close_ep = |ep: Option<u64>| {
            if let Some(h) = ep {
                sys::handle_close(h);
            }
        };
        let Ok(req) = file::decode_request(msg) else {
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
        let (is_dir, conn_rights, node, owner) = {
            let c = self
                .core
                .conn(key)
                .expect("a request came from a live connection");
            (c.is_dir, c.rights, c.node, c.owner)
        };
        // (what this request creates belongs to the connection's owner)
        self.fs.set_actor(owner);
        if req.op != op::CLONE
            && req.op != op::ACCOUNT
            && req.op != op::SYNC
            && !matches!(req.op, op::ATTR_SET | op::ATTR_GET | op::ATTR_REMOVE)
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
                    owner,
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
                        close_ep(endpoint);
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
                // `c`, the file bytes (OD197): the payload, empty for none of its own
                let Some(file_bytes) =
                    file::account_file_bytes(req.payload).and_then(Limits2::file_bytes_from_wire)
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
                // (the account's file bytes: an owner of its own under this connection's)
                let cap = if file_bytes == u32::MAX {
                    0
                } else {
                    file_bytes as usize
                };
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
                let new_owner = match self.fs.owner_open(owner, cap) {
                    Ok(o) => o,
                    Err(e) => {
                        let _ = self.core.accounts().close(account);
                        close_ep(endpoint);
                        // (the owner table could not grow: the heap's refusal is NO_MEMORY, not a full account, OD409 (7); QDEF2)
                        let st = err_status(e, 0);
                        self.send(rq, txid, st, 0, &[], None);
                        return;
                    }
                };
                let opened = self.open(
                    account,
                    new_owner,
                    node,
                    conn_rights,
                    &[],
                    0,
                    req.rights,
                    true,
                    endpoint.unwrap(),
                );
                // (the connection holds the owner now, or there is none)
                self.fs.owner_release(new_owner);
                match opened {
                    Ok(kind) => self.send(rq, txid, 0, u64::from(kind), &[], None),
                    Err(s) => {
                        let _ = self.core.accounts().close(account);
                        close_ep(endpoint);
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
                // (the page is gathered on the stack, the names borrowed from the tree: a listing allocates only its reply, as a stat does, so a server whose heap is
                // full still answers it)
                const PAGE_ENTRIES: usize = 128;
                let mut page = [file::DirEntry {
                    is_dir: false,
                    is_link: false,
                    name: &[],
                }; PAGE_ENTRIES];
                let mut n = 0;
                let listed = self
                    .fs
                    .read_dir_visit(node, cookie, PAGE_ENTRIES, |name, k| {
                        page[n] = file::DirEntry {
                            is_dir: k == Kind::Dir,
                            is_link: k == Kind::Symlink,
                            name,
                        };
                        n += 1;
                        Ok(())
                    });
                match listed {
                    Ok(()) => match entries_reply(txid, &page[..n], file::dir_page(req.b)) {
                        Ok(out) => {
                            if self.core.reply(rq, out, None) == Sent::Closed {
                                self.release_closed();
                            }
                        }
                        Err(_) => self.send(rq, txid, Status::NoMemory.code(), 0, &[], None),
                    },
                    Err(e) => self.send(rq, txid, err_status(e, 0), 0, &[], None),
                }
            }
            op::MKDIR | op::UNLINK => {
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let r = if req.op == op::MKDIR {
                    self.fs.mkdir(node, req.payload).map(|_| ())
                } else {
                    self.fs.unlink(node, req.payload)
                };
                let st = r.map_or_else(|e| err_status(e, req.payload.len()), |_| 0);
                self.send(rq, txid, st, 0, &[], None);
            }
            op::RENAME => {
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
                        // EXCLUSIVE: the target name must be free (an existing one answers EXISTS and nothing moves)
                        if req.flags & flags::EXCLUSIVE != 0 {
                            self.fs.rename_noreplace(from, old_last, to, new_last)
                        } else {
                            self.fs.rename(from, old_last, to, new_last)
                        }
                    });
                let st =
                    r.map_or_else(|e| err_status(e, new_last.len().max(old_last.len())), |_| 0);
                self.send(rq, txid, st, 0, &[], None);
            }
            // memory has nothing to commit: a sync succeeds (SQLite syncs its journal)
            op::SYNC => self.send(rq, txid, 0, 0, &[], None),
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
                    Err(e) => self.send(rq, txid, err_status(e, 0), 0, &[], None),
                }
            }
            op::SETSIZE => {
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let st = self
                    .fs
                    .set_size(node, req.a)
                    .map_or_else(|e| err_status(e, 0), |_| 0);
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
                match self.fs.kind(node) {
                    Ok(Kind::Image) => {
                        let (off, total) = self.fs.image_extent(node).unwrap_or((0, 0));
                        let start = req.a.min(total);
                        let n = (total - start).min(len as u64) as usize;
                        let mut buf: Vec<u8> = Vec::new();
                        if buf.try_reserve_exact(n).is_err() {
                            return self.send(rq, txid, status::QUOTA, 0, &[], None);
                        }
                        buf.resize(n, 0);
                        if n > 0 {
                            let r = sys::vmo_read(self.image_vmo, off + start, buf.as_mut_ptr(), n);
                            if r.status != 0 {
                                return self.send(rq, txid, r.status, 0, &[], None);
                            }
                        }
                        self.send(rq, txid, 0, n as u64, &buf, None);
                    }
                    Ok(_) => match self.fs.read(node, req.a, len) {
                        Ok(data) => self.send(rq, txid, 0, data.len() as u64, &data, None),
                        Err(e) => self.send(rq, txid, err_status(e, 0), 0, &[], None),
                    },
                    Err(e) => self.send(rq, txid, err_status(e, 0), 0, &[], None),
                }
            }
            op::WRITE => {
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                match self.fs.write(node, req.a, req.payload) {
                    Ok(n) => self.send(rq, txid, 0, n as u64, &[], None),
                    Err(e) => self.send(rq, txid, err_status(e, 0), 0, &[], None),
                }
            }
            op::APPEND => {
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let r = self
                    .fs
                    .size(node)
                    .and_then(|at| Ok((at, self.fs.write(node, at, req.payload)?)));
                match r {
                    Ok((at, n)) => self.send(rq, txid, 0, n as u64, &at.to_le_bytes(), None),
                    Err(e) => self.send(rq, txid, err_status(e, 0), 0, &[], None),
                }
            }
            // (a file of memfsd's is read and written by the protocol: a data handle would pin it, SIO4)
            op::DATA_VMO => self.send(rq, txid, Status::NotSupported.code(), 0, &[], None),
            op::SYMLINK => {
                if !need(pr::CREATE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                // `a` bytes of path, then the target (as `fsd` takes it)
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
                let st = r.map_or_else(|e| err_status(e, last.len()), |_| 0);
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
                // (the link is the last component: only links in the middle stop the walk)
                if self.link_on_path(node, &comps, false) {
                    return self.send_status(rq, txid, status::SYMLINK);
                }
                match self
                    .fs
                    .walk(node, &comps)
                    .and_then(|id| self.fs.read_link(id))
                {
                    Ok(t) => self.send(rq, txid, 0, t.len() as u64, &t, None),
                    Err(e) => self.send(rq, txid, err_status(e, 0), 0, &[], None),
                }
            }
            // (the advisory POSIX attributes: `chmod`, `chown` and their descriptor forms; the files of /tmp can carry them)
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
                let st = self
                    .fs
                    .attr_set(node, name, ty, value)
                    .map_or_else(|e| err_status(e, name.len()), |_| 0);
                self.send(rq, txid, st, 0, &[], None);
            }
            op::ATTR_GET => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                match self.fs.attr_get(node, req.payload) {
                    Ok((ty, v)) => self.send(rq, txid, 0, ty as u64, &v, None),
                    Err(e) => self.send(rq, txid, err_status(e, req.payload.len()), 0, &[], None),
                }
            }
            op::ATTR_REMOVE => {
                if !need(pr::WRITE) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                let st = self
                    .fs
                    .attr_remove(node, req.payload)
                    .map_or_else(|e| err_status(e, req.payload.len()), |_| 0);
                self.send(rq, txid, st, 0, &[], None);
            }
            op::GETVMO => {
                if !need(pr::READ) {
                    return self.send(rq, txid, denied, 0, &[], None);
                }
                // The handle's rights: WRITE only on a connection that may write (Q-PXM Q3). A file of the boot image is read-only
                // whatever the connection says.
                let rights = if need(pr::WRITE) {
                    FILE_VMO_RIGHTS_WRITE
                } else {
                    FILE_VMO_RIGHTS
                };
                match self.fs.kind(node) {
                    Ok(Kind::Image) => {
                        let (off, len) = self.fs.image_extent(node).unwrap_or((0, 0));
                        // The file's own VMO, read-only: the file starts at offset 0 of it.
                        let v = match self.file_vmo(node, off, len) {
                            Ok(v) => v,
                            Err(st) => return self.send(rq, txid, st, 0, &[], None),
                        };
                        let d = sys::handle_duplicate(v, FILE_VMO_RIGHTS);
                        if d.status != 0 {
                            return self.send(rq, txid, d.status, 0, &[], None);
                        }
                        self.send(rq, txid, 0, 0, &len.to_le_bytes(), Some(d.a1 as u64));
                    }
                    Ok(Kind::File) => {
                        // A file in memory is its own VMO (T16): made at the first request (or the first byte), kept while the file lives, so
                        // what a mapping shows, `read` and `write` are one thing. The server's handle is the only one with COMMIT.
                        let made = self.fs.share_file(node, |st, file, len| {
                            st.share(file, len).map(|v| (*v, len as u64))
                        });
                        let (v, len) = match made {
                            Ok(x) => x,
                            Err(e) => return self.send(rq, txid, err_status(e, 0), 0, &[], None),
                        };
                        let d = sys::handle_duplicate(v, rights);
                        if d.status != 0 {
                            return self.send(rq, txid, d.status, 0, &[], None);
                        }
                        self.send(rq, txid, 0, 0, &len.to_le_bytes(), Some(d.a1 as u64));
                    }
                    // a directory or a symlink has no bytes to map
                    _ => self.send(rq, txid, status::BAD_REQUEST, 0, &[], None),
                }
            }
            _ => self.send(rq, txid, status::BAD_REQUEST, 0, &[], None),
        }
    }

    /// The VMO of image file `node` (its data at `off`, `len` bytes, in the image): the one made earlier, or a new read-only PRIVATE child of the
    /// image over the file's pages (`proto::bootimg` starts every file on a page and zeros the rest of its last page: the kernel builds the image, and
    /// `init`, `sessiond` and `authd` check the padding with `parse`; memfsd reads only the table), narrowed to
    /// `FILE_VMO_RIGHTS`; an empty file's is one zero page of its own (a child cannot be empty, and the page of the image at an empty file's offset
    /// is the next file's). The error is the status to answer.
    fn file_vmo(&mut self, node: NodeId, off: u64, len: u64) -> Result<u64, i32> {
        if let Some(&(_, v)) = self.file_vmos.iter().find(|(n, _)| *n == node) {
            return Ok(v);
        }
        if self.file_vmos.try_reserve(1).is_err() {
            return Err(status::QUOTA);
        }
        let made = if len == 0 {
            sys::vmo_create(1)
        } else {
            sys::vmo_create_child(
                self.image_vmo,
                off,
                len.div_ceil(4096).saturating_mul(4096),
                0,
                rt::abi::child_flags::PRIVATE,
            )
        };
        if made.status != 0 {
            return Err(made.status);
        }
        let r = sys::handle_replace(made.a1 as u64, FILE_VMO_RIGHTS);
        if r.status != 0 {
            // (the handle is invalid after a replace that got past its checks; closing it covers one that did not)
            sys::handle_close(made.a1 as u64);
            return Err(r.status);
        }
        let v = r.a1 as u64;
        self.file_vmos.push((node, v));
        Ok(v)
    }

    /// What `STAT` says about `id`: the kind, size, time and the advisory POSIX attributes (USER-VIEW-SPEC section 6). The
    /// programs of the boot image (`/bin/*`, read-only image files that cannot carry attributes) are executable by default.
    fn stat_info(&self, id: NodeId) -> Result<file::StatInfo, Error> {
        let kind = self.fs.kind(id)?;
        let attr = |name: &[u8]| self.fs.attr_get(id, name).ok().map(|(_, v)| v);
        let mut mode = file::attr_u32(attr(file::ATTR_POSIX_MODE).as_deref());
        if mode == file::ABSENT && kind == Kind::Image {
            let in_bin = self
                .fs
                .lookup(ROOT, b"bin")
                .is_ok_and(|bin| self.fs.parent(id) == Ok(bin));
            mode = if in_bin { 0o755 } else { 0o644 };
        }
        Ok(file::StatInfo {
            kind: kind_byte(kind),
            size: self.fs.size(id)?,
            mtime: self.fs.mtime(id)?,
            mode,
            uid: file::attr_u32(attr(file::ATTR_POSIX_UID).as_deref()),
            gid: file::attr_u32(attr(file::ATTR_POSIX_GID).as_deref()),
        })
    }

    fn stat_reply(&mut self, rq: Req, txid: u32, target: Result<NodeId, Error>) {
        match target.and_then(|id| self.stat_info(id)) {
            Ok(s) => self.send(rq, txid, 0, s.size, &s.to_bytes(), None),
            Err(e) => self.send(rq, txid, err_status(e, 0), 0, &[], None),
        }
    }

    /// Open (or clone, with an empty `path`) a node and bind `endpoint` to it. Returns the kind
    /// byte (1 file, 2 directory) or a status.
    #[allow(clippy::too_many_arguments)]
    fn open(
        &mut self,
        account: svc::AccountId,
        owner: memfs::OwnerId,
        dir: NodeId,
        dir_rights: u32,
        path: &[u8],
        fl: u16,
        want: u32,
        same_rights: bool,
        endpoint: u64,
    ) -> Result<u8, i32> {
        let denied = Status::AccessDenied.code();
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
            let parent = self.fs.walk(dir, parents).map_err(|e| err_status(e, 0))?;
            match self.fs.lookup(parent, last) {
                Ok(id) => {
                    if fl & flags::CREATE != 0 && fl & flags::EXCLUSIVE != 0 {
                        return Err(status::EXISTS);
                    }
                    (id, false)
                }
                Err(Error::NotFound) if fl & flags::CREATE != 0 => {
                    if dir_rights & pr::CREATE == 0 {
                        return Err(denied);
                    }
                    let id = self
                        .fs
                        .create_file(parent, last)
                        .map_err(|e| err_status(e, last.len()))?;
                    (id, true)
                }
                Err(e) => return Err(err_status(e, last.len())),
            }
        };
        let kind = self.fs.kind(target).map_err(|e| err_status(e, 0))?;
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
        let key = match self.add_conn(account, owner, endpoint, target, want, is_dir) {
            Ok(key) => key,
            // the server's heap cannot grow by it: the one reply a program can tell from a full account
            Err(svc::Refuse::NoMemory) => return undo(self, Status::NoMemory.code()),
            Err(svc::Refuse::Quota) => return undo(self, status::QUOTA),
            // not something the port can watch (an event or a VMO passed as the "endpoint")
            Err(_) => return undo(self, status::BAD_REQUEST),
        };
        // Truncate last: nothing destructive happens unless the open succeeds.
        if fl & flags::TRUNCATE != 0 {
            if let Err(e) = self.fs.set_size(target, 0) {
                self.close_conn(key);
                return Err(err_status(e, 0));
            }
        }
        Ok(kind_byte(kind))
    }
}

/// The image names a session's root is built from, and where each appears: `home_src` (a directory of the image, `home` by
/// default) is `/home`; the image's `homes/` (every user's own directory) and `etc/profiles/` (the profiles) are never part of
/// a session's root, so no session can reach another's home or read the profiles (USER-VIEW-SPEC section 10, step UV5).
fn session_name(name: &[u8], home_src: &[u8]) -> Option<Vec<u8>> {
    let under =
        |dir: &[u8]| name.len() > dir.len() && name.starts_with(dir) && name[dir.len()] == b'/';
    // the session's own home first (it may be a directory below `homes/`)
    if home_src != b"home" && under(home_src) {
        return Some([&b"home"[..], &name[home_src.len()..]].concat());
    }
    if under(b"homes") || under(b"etc/profiles") {
        return None;
    }
    if home_src != b"home" && under(b"home") {
        return None;
    }
    Some(name.to_vec())
}

fn build_tree(fs: &mut Fs, entries: &[proto::bootimg::Entry], home_src: &[u8]) -> Option<()> {
    let tmp = fs.mkdir(ROOT, b"tmp").ok()?;
    let _ = tmp;
    // `/home` exists even when the profile's home has nothing in it
    match fs.mkdir(ROOT, b"home") {
        Ok(_) | Err(Error::Exists) => {}
        Err(_) => return None,
    }
    for e in entries {
        let Some(name) = session_name(e.name, home_src) else {
            continue;
        };
        let comps = rt::paths::components(&name).ok()?;
        // `tmp` is the one writable directory and is made above: an image name may not use it
        if comps[0] == b"tmp" {
            return None;
        }
        let (last, parents) = comps.split_last()?;
        let mut at = ROOT;
        for c in parents {
            at = match fs.lookup(at, c) {
                Ok(id) => id,
                Err(Error::NotFound) => fs.mkdir(at, c).ok()?,
                Err(_) => return None,
            };
        }
        fs.add_image_file(at, last, u64::from(e.offset), u64::from(e.size))
            .ok()?;
    }
    // The skeleton (USER-VIEW-SPEC section 7, UV2): the directories a session's namespace hangs things on, empty here (`/dev`,
    // `/mnt` and `/svc` are mount points other servers are bound over in a program's table; `/lib`, `/include` and `/share`
    // wait for what is installed), and `/usr`, a real directory of compatibility links to the real ones (ported software
    // hardcodes `/usr/bin/env`, `/usr/lib`, ...; nothing is installed under it).
    for name in [&b"dev"[..], b"mnt", b"svc", b"lib", b"include", b"share"] {
        match fs.mkdir(ROOT, name) {
            Ok(_) | Err(Error::Exists) => {}
            Err(_) => return None,
        }
    }
    let usr = fs.mkdir(ROOT, b"usr").ok()?;
    for (name, target) in [
        (&b"bin"[..], &b"../bin"[..]),
        (b"lib", b"../lib"),
        (b"include", b"../include"),
        (b"share", b"../share"),
    ] {
        fs.symlink(usr, name, target, ROOT).ok()?;
    }
    // Everything that came from the boot image is read-only; so is the root (no new top-level
    // names); `/tmp` stays writable.
    fn lock(fs: &mut Fs, dir: NodeId) {
        let names: Vec<(Vec<u8>, Kind)> = fs.read_dir(dir, None, usize::MAX).unwrap_or_default();
        for (name, k) in names {
            if let Ok(id) = fs.lookup(dir, &name) {
                if name != b"tmp" || dir != ROOT {
                    if k == Kind::Dir {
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
    let mut fs = Fs::with_store(limits, PagedStore::new(SysVmos));
    // the whole pool is the root owner's room, in the whole chunks the server holds (OD197)
    fs.set_held_limit(POOL.file_bytes as usize);
    // the profile's home: a directory of the image that is `/home` in this session (default `home`)
    let home_src = env.var(b"HOME_SRC").unwrap_or(b"home").to_vec();
    if build_tree(&mut fs, &entries, &home_src).is_none() {
        return 6;
    }
    let p = sys::port_create();
    if p.status != 0 {
        return 7;
    }
    let mut server = Server {
        fs,
        core: Core::new(
            p.a1 as u64,
            POOL,
            file::MAX_MESSAGE,
            1,
            HOLD_TIMEOUT,
            rt::service::Frame::File,
        ),
        image_vmo,
        file_vmos: Vec::new(),
        link_stop: None,
    };
    // The service channel is the root directory connection with every right.
    if server
        .add_conn(svc::ROOT, memfs::ROOT_OWNER, root_ch, ROOT, pr::ALL, true)
        .is_err()
    {
        return 9;
    }
    service::run(&mut server)
}
