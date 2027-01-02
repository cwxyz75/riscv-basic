//! The host fixture of the protocol tests: a model of the runtime's connection table (`Model`) and a backend over the pure `memfs` tree (`MemBackend`),
//! the same data layer `memfsd` serves, with no VMOs and no owners. The backend can also be told to miss, as `fsd`'s block cache does.

#![allow(dead_code)]

use fileserver::{
    Backend, Conn, Kind, Lent, Outcome, QueryReply, Req, Sent, Server, Token, Transport,
};
use proto::file::{self, op, rights as pr, status, StatInfo};
use std::collections::{BTreeMap, BTreeSet};
use svc::{AccountId, Accounts, Limits, Refuse};

pub use falloc::FVec;

/// The volume id the model's stat says.
pub const VOLUME: u64 = 0x5eed;

/// The runtime's `Core`, as far as the handler uses it. Channels numbered `BAD_CHANNEL` and above are not a channel end the port can watch.
pub const BAD_CHANNEL: u64 = 1 << 40;

/// Run `f` with the model's own allocations exempt from a test's failing allocator (the model is not the code under test).
pub fn exempt<R>(f: impl FnOnce() -> R) -> R {
    failalloc::EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let r = f();
    failalloc::EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    r
}

pub struct Model {
    pub accounts: Accounts,
    pub conns: BTreeMap<u64, (AccountId, Conn<u32, ()>)>,
    pub closed: Vec<Conn<u32, ()>>,
    pub replies: Vec<(Req, Vec<u8>, Option<u64>)>,
    pub closed_handles: BTreeSet<u64>,
    /// Every close, in order (a handle closed twice shows twice).
    pub close_log: Vec<u64>,
    /// A handle that is the peer of another (the other end of a channel), for `koids`.
    pub peers: std::collections::BTreeMap<u64, u64>,
    /// A handle that is a duplicate of another (one koid), for `koids`.
    pub same_koid: std::collections::BTreeMap<u64, u64>,
    /// The waiters a lock grant was written to, in order, and the ends that are gone (a write to one of these fails).
    pub notified: Vec<u64>,
    pub gone: BTreeSet<u64>,
    /// The connections whose client has closed, the close not yet taken.
    pub dead: BTreeSet<u64>,
    pub parked_keys: BTreeSet<u64>,
    pub last_key: u64,
    next_key: u64,
    /// Refuse the next `try_add_conn` with this (the connection cannot be made: the server's heap or the account's room).
    pub add_refusal: Option<Refuse>,
}

impl Model {
    pub fn new() -> Model {
        Model {
            accounts: Accounts::new(Limits::NONE).unwrap(),
            conns: BTreeMap::new(),
            closed: Vec::new(),
            replies: Vec::new(),
            closed_handles: BTreeSet::new(),
            close_log: Vec::new(),
            peers: std::collections::BTreeMap::new(),
            same_koid: std::collections::BTreeMap::new(),
            notified: Vec::new(),
            gone: BTreeSet::new(),
            dead: BTreeSet::new(),
            parked_keys: BTreeSet::new(),
            last_key: 0,
            next_key: 1,
            add_refusal: None,
        }
    }
}

impl Transport<Conn<u32, ()>> for Model {
    fn conn(&self, key: u64) -> Option<&Conn<u32, ()>> {
        self.conns.get(&key).map(|(_, c)| c)
    }

    fn conn_mut(&mut self, key: u64) -> Option<&mut Conn<u32, ()>> {
        self.conns.get_mut(&key).map(|(_, c)| c)
    }

    fn account_of(&self, key: u64) -> Option<AccountId> {
        self.conns.get(&key).map(|(a, _)| *a)
    }

    fn admit(&mut self, account: AccountId) -> Result<(), Refuse> {
        if self.accounts.would_admit_conn(account) {
            Ok(())
        } else {
            Err(Refuse::Quota)
        }
    }

    fn open_account(&mut self, parent: AccountId, limits: Limits) -> Result<AccountId, Refuse> {
        self.accounts.open(parent, limits)
    }

    fn close_account(&mut self, account: AccountId) {
        let _ = self.accounts.close(account);
    }

    fn charge_held(&mut self, account: AccountId, bytes: u32) -> Result<(), Refuse> {
        self.accounts.charge_held(account, bytes)
    }

    fn release_held(&mut self, account: AccountId, bytes: u32) {
        self.accounts.release_held(account, bytes);
    }

    fn try_add_conn(
        &mut self,
        ch: u64,
        account: AccountId,
        conn: Conn<u32, ()>,
    ) -> Result<u64, Refuse> {
        if ch >= BAD_CHANNEL {
            return Err(Refuse::Invalid);
        }
        if let Some(r) = self.add_refusal.take() {
            return Err(r);
        }
        self.accounts.charge_conn(account)?;
        let key = self.next_key;
        self.next_key += 1;
        exempt(|| self.conns.insert(key, (account, conn)));
        self.last_key = key;
        Ok(key)
    }

    fn close_conn(&mut self, key: u64) {
        if let Some((a, c)) = self.conns.remove(&key) {
            self.accounts.release_conn(a);
            self.accounts.reap(a);
            exempt(|| self.closed.push(c));
        }
        self.parked_keys.remove(&key);
    }

    fn peer_closed(&mut self, key: u64) -> bool {
        self.dead.contains(&key)
    }

    fn pop_closed(&mut self) -> Option<Conn<u32, ()>> {
        self.closed.pop()
    }

    fn reply(&mut self, rq: Req, bytes: FVec<u8>, handle: Option<u64>) -> Sent {
        // (the model's own copy is not the code under test's: a test that fails the handler's allocations leaves it alone)
        failalloc::EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.replies.push((rq, bytes.to_vec(), handle));
        failalloc::EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        Sent::Sent
    }

    fn reply_copy(&mut self, rq: Req, bytes: &[u8], handle: Option<u64>) -> Sent {
        exempt(|| self.replies.push((rq, bytes.to_vec(), handle)));
        Sent::Sent
    }

    fn close_handle(&mut self, handle: u64) {
        exempt(|| {
            self.closed_handles.insert(handle);
            self.close_log.push(handle);
        });
    }

    fn notify(&mut self, handle: u64) -> bool {
        self.closed_handles.insert(handle);
        self.close_log.push(handle);
        if self.gone.contains(&handle) {
            return false;
        }
        self.notified.push(handle);
        true
    }

    fn koids(&mut self, handle: u64) -> (u64, u64) {
        // (every handle has a koid of its own; `peers` says whose peer it is)
        let peer = self.peers.get(&handle).map_or(0, |p| p + 1000);
        let own = self.same_koid.get(&handle).copied().unwrap_or(handle);
        (own + 1000, peer)
    }

    fn park(&mut self, key: u64) {
        self.parked_keys.insert(key);
    }

    fn resume(&mut self, key: u64) {
        self.parked_keys.remove(&key);
    }
}

/// The wire status of a failure of the tree, as `memfsd` answers it.
pub fn err_status(e: memfs::Error, name_len: usize) -> i32 {
    use memfs::Error as E;
    match e {
        E::NotFound => status::NOT_FOUND,
        E::Exists => status::EXISTS,
        E::NotEmpty => status::NOT_EMPTY,
        E::IsDirectory => status::IS_DIRECTORY,
        E::NotDirectory => status::NOT_DIRECTORY,
        E::Quota => status::QUOTA,
        E::NoMemory => abi::status::Status::NoMemory.code(),
        E::TooBig => abi::status::Status::TooBig.code(),
        E::ReadOnly => abi::status::Status::AccessDenied.code(),
        E::BadName if name_len > file::MAX_COMPONENT => status::NAME_TOO_LONG,
        E::BadEncoding => status::BAD_NAME,
        E::BadName | E::BadRange | E::Invalid => status::BAD_REQUEST,
        E::NoAttr => status::NO_ATTR,
        E::NoIndex => status::NO_INDEX,
        E::BadValue => status::BAD_VALUE,
        E::BadTarget => status::BAD_TARGET,
    }
}

fn kind_of(k: memfs::Kind) -> Kind {
    match k {
        memfs::Kind::Dir => Kind::Dir,
        memfs::Kind::Symlink => Kind::Symlink,
        memfs::Kind::Socket => Kind::Socket,
        _ => Kind::File,
    }
}

/// The handle `get_vmo` hands out (a made-up number: the model has no kernel).
pub const VMO_HANDLE: u64 = 7777;

/// The handle the exec form hands out.
pub const EXEC_HANDLE: u64 = 7778;

/// The tree under test, and the simulation of a storage that misses.
pub struct MemBackend {
    pub fs: memfs::Fs,
    /// Answer `NOT_SUPPORTED` for attributes, indexes and queries (a server without them).
    pub bare: bool,
    /// The next attempts miss (`fsd`'s cache): they say nothing, change nothing, and wait for the wait `miss_wait` says.
    pub miss: bool,
    pub miss_wait: u64,
    missed_now: bool,
    /// Parked requests by the wait they have: the backend's own table, looked up by the event of the wait.
    pub waits: BTreeMap<u64, Token>,
    pub begins: u32,
    pub changed: Vec<u32>,
    pub reads_after: Vec<(u32, u64, u64)>,
    pub closed_conns: u32,
    /// Give a stream with every open of a file (STR9): `open_data` records `(node, rights, append)` and answers `STREAM_BASE + n`.
    pub streams: bool,
    /// Refuse the next `open_data` with this status.
    pub stream_refusal: Option<i32>,
    pub stream_log: Vec<(u32, u32, bool)>,
    /// The model of the lenders (STR17): per node, the connections counted at its read and its write lender, the lenders made and closed (a lender is made when its
    /// count rises from 0 and closed when it falls to 0), and the handles that were answered.
    pub lent: BTreeMap<u32, [u32; 2]>,
    /// What `conn_added` answers, instead of holding the node.
    pub hold_refusal: Option<i32>,
    pub lenders_made: u32,
    pub lenders_closed: u32,
    /// Refuse an `open_data` that would make a new lender with this status (the server's job at its limit).
    pub lender_refusal: Option<i32>,
    /// Refuse the next `set_size` with this status (a truncate that fails after the connection is made).
    pub set_size_refusal: Option<i32>,
    /// A server that cannot hold a channel (`fsd`): `MKSOCK` answers `NOT_SUPPORTED`.
    pub no_sockets: bool,
    /// The duplicates `connsock` made (`DUP_BASE` and up), each with the node's handle it is a duplicate of.
    pub dups: u64,
    pub dup_of: BTreeMap<u64, u64>,
    /// The files are kept Files, as `memfsd`'s boot-image files are: the exec form makes nothing.
    pub kept_files: bool,
    /// The exec Files the kernel would say are held (each exec `get_vmo` adds one; a test takes them away).
    pub exec_live: u32,
    /// The holders that can write, beyond the connections counted at a write lender (a stream or a mapping that outlived its connection).
    pub write_live: u32,
    /// The files let go since the handler last asked.
    pub let_go: Vec<u32>,
}

/// The first number `connsock` hands out for a duplicate (a made-up number: the model has no kernel).
pub const DUP_BASE: u64 = 50_000;

/// The first handle number `open_data` hands out (a made-up number: the model has no kernel).
pub const STREAM_BASE: u64 = 9000;

impl MemBackend {
    pub fn new() -> MemBackend {
        MemBackend {
            fs: memfs::Fs::new(memfs::Limits::default()).unwrap(),
            bare: false,
            miss: false,
            miss_wait: 0,
            missed_now: false,
            waits: BTreeMap::new(),
            begins: 0,
            changed: Vec::new(),
            reads_after: Vec::new(),
            closed_conns: 0,
            streams: false,
            stream_refusal: None,
            hold_refusal: None,
            stream_log: Vec::new(),
            lent: BTreeMap::new(),
            lenders_made: 0,
            lenders_closed: 0,
            lender_refusal: None,
            set_size_refusal: None,
            no_sockets: false,
            dups: 0,
            dup_of: BTreeMap::new(),
            kept_files: false,
            exec_live: 0,
            write_live: 0,
            let_go: Vec::new(),
        }
    }

    fn lend(&mut self, node: u32, l: Lent) -> Result<(), i32> {
        let i = match l {
            Lent::None => return Ok(()),
            Lent::Read => 0,
            Lent::Write => 1,
        };
        if self.lent.get(&node).map_or(0, |c| c[i]) == 0 {
            if let Some(st) = self.lender_refusal.take() {
                return Err(st);
            }
            self.lenders_made += 1;
        }
        let c = exempt(|| self.lent.entry(node).or_insert([0, 0]));
        c[i] += 1;
        Ok(())
    }

    fn unlend_one(&mut self, node: u32, l: Lent) {
        let i = match l {
            Lent::None => return,
            Lent::Read => 0,
            Lent::Write => 1,
        };
        let c = exempt(|| self.lent.entry(node).or_insert([0, 0]));
        assert!(c[i] > 0, "a lender's count never falls below 0");
        c[i] -= 1;
        if c[i] == 0 {
            self.lenders_closed += 1;
        }
    }

    /// The connections counted at `node`'s (read, write) lender.
    pub fn lent_counts(&self, node: u32) -> (u32, u32) {
        self.lent.get(&node).map_or((0, 0), |c| (c[0], c[1]))
    }

    fn live(&self) -> Result<(), i32> {
        if self.missed_now {
            Err(status::IO_ERROR)
        } else {
            Ok(())
        }
    }
}

impl Backend for MemBackend {
    type Node = u32;
    type Ext = ();
    type Wait = u64;

    fn begin(&mut self, _runs: u32) {
        self.begins += 1;
        // (the miss is the attempt's first read: everything after it fails and says nothing)
        self.missed_now = self.miss;
    }

    fn end(&mut self, _runs: u32) -> Option<u64> {
        std::mem::take(&mut self.missed_now).then_some(self.miss_wait)
    }

    fn park(&mut self, token: Token, wait: u64) {
        self.waits.insert(wait, token);
    }

    fn before_reply(&mut self) -> Outcome {
        if self.miss {
            self.missed_now = true;
        }
        if self.missed_now {
            Outcome::Suspend
        } else {
            Outcome::Proceed
        }
    }

    fn missed(&mut self) -> bool {
        self.missed_now
    }

    fn changed(&mut self, node: u32) {
        exempt(|| self.changed.push(node));
    }

    fn child_ext(&mut self, _parent: &(), _account_file_bytes: Option<u32>) -> Result<(), i32> {
        Ok(())
    }

    fn conn_added(&mut self, node: u32) -> Result<(), i32> {
        if let Some(st) = self.hold_refusal {
            return Err(st);
        }
        self.fs.retain(node).map_err(|e| err_status(e, 0))
    }

    fn conn_unadded(&mut self, node: u32) {
        self.fs.release(node);
    }

    fn conn_closed(&mut self, conn: Conn<u32, ()>) {
        self.closed_conns += 1;
        self.unlend_one(conn.node, conn.lent);
        // (the tree is the model's: its own allocations are not the handler's)
        exempt(|| self.fs.release(conn.node));
    }

    fn open_data(
        &mut self,
        _ext: &(),
        node: u32,
        rights: u32,
        append: bool,
    ) -> Result<Option<(u64, Lent)>, i32> {
        if let Some(st) = self.stream_refusal.take() {
            return Err(st);
        }
        if !self.streams {
            return Ok(None);
        }
        let lent = if rights & pr::WRITE != 0 {
            Lent::Write
        } else if rights & pr::READ != 0 {
            Lent::Read
        } else {
            return Ok(None);
        };
        self.lend(node, lent)?;
        exempt(|| self.stream_log.push((node, rights, append)));
        Ok(Some((STREAM_BASE + self.stream_log.len() as u64, lent)))
    }

    fn unlend(&mut self, node: u32, lent: Lent) {
        self.unlend_one(node, lent);
    }

    fn by_stream(&mut self, _node: u32) -> bool {
        self.streams
    }

    fn kind(&mut self, node: u32) -> Result<Kind, i32> {
        self.fs
            .kind(node)
            .map(kind_of)
            .map_err(|e| err_status(e, 0))
    }

    fn lookup(&mut self, dir: u32, name: &[u8]) -> Result<u32, i32> {
        self.fs
            .lookup(dir, name)
            .map_err(|e| err_status(e, name.len()))
    }

    fn walk(&mut self, root: u32, comps: &[&[u8]]) -> Result<u32, i32> {
        self.fs.walk(root, comps).map_err(|e| err_status(e, 0))
    }

    fn read_link(&mut self, node: u32, out: &mut FVec<u8>) -> Result<(), i32> {
        let t = self.fs.read_link(node).map_err(|e| err_status(e, 0))?;
        out.try_extend_from_slice(t).map_err(|_| -5)
    }

    fn create_file(&mut self, dir: u32, name: &[u8]) -> Result<u32, i32> {
        self.live()?;
        self.fs
            .create_file(dir, name)
            .map_err(|e| err_status(e, name.len()))
    }

    fn mkdir(&mut self, dir: u32, name: &[u8]) -> Result<(), i32> {
        self.live()?;
        self.fs
            .mkdir(dir, name)
            .map(|_| ())
            .map_err(|e| err_status(e, name.len()))
    }

    fn unlink(&mut self, dir: u32, name: &[u8]) -> Result<(), i32> {
        self.live()?;
        self.fs
            .unlink(dir, name)
            .map_err(|e| err_status(e, name.len()))
    }

    fn rename(
        &mut self,
        _root: u32,
        from: u32,
        from_name: &[u8],
        to: u32,
        to_name: &[u8],
        exclusive: bool,
    ) -> Result<(), i32> {
        self.live()?;
        let r = if exclusive {
            self.fs.rename_noreplace(from, from_name, to, to_name)
        } else {
            self.fs.rename(from, from_name, to, to_name)
        };
        r.map_err(|e| err_status(e, from_name.len().max(to_name.len())))
    }

    fn symlink(&mut self, root: u32, dir: u32, name: &[u8], target: &[u8]) -> Result<(), i32> {
        self.live()?;
        self.fs
            .symlink(dir, name, target, root)
            .map(|_| ())
            .map_err(|e| err_status(e, name.len()))
    }

    fn mksock(
        &mut self,
        dir: u32,
        name: &[u8],
        mode: u32,
        ty: u8,
        with_owner: bool,
        handle: u64,
    ) -> Result<(), i32> {
        self.live()?;
        if self.no_sockets {
            return Err(abi::status::Status::NotSupported.code());
        }
        let tag = with_owner.then_some(handle);
        self.fs
            .mksock(dir, name, mode, ty, handle, tag)
            .map(|_| ())
            .map_err(|e| err_status(e, name.len()))
    }

    fn connsock(&mut self, node: u32) -> Result<(u8, u64), i32> {
        let (ty, h) = self.fs.socket_of(node).map_err(|e| match e {
            memfs::Error::Invalid => status::BAD_REQUEST,
            e => err_status(e, 0),
        })?;
        // (a duplicate: the model makes a number of its own for each, and says which handle it is of)
        self.dups += 1;
        let d = DUP_BASE + self.dups;
        exempt(|| self.dup_of.insert(d, h));
        Ok((ty, d))
    }

    fn dead_handle(&mut self) -> Option<u64> {
        self.fs.take_dead_handle()
    }

    fn is_readonly(&mut self, node: u32) -> Result<bool, i32> {
        self.fs.is_readonly(node).map_err(|e| err_status(e, 0))
    }

    fn read_dir(
        &mut self,
        dir: u32,
        cookie: Option<&[u8]>,
        max: usize,
        visit: &mut dyn FnMut(&[u8], Kind, u64) -> bool,
    ) -> Result<(), i32> {
        let mut going = true;
        let fs = &self.fs;
        let r = fs.read_dir_visit(dir, cookie, max, |name, k| {
            if going {
                // (an entry's id is its node's: the tree's own lookup says which)
                let id = fs.lookup(dir, name).map_or(0, |n| u64::from(n) + 1);
                going = visit(name, kind_of(k), id);
            }
            Ok(())
        });
        r.map_err(|e| err_status(e, 0))
    }

    fn node_id(&mut self, node: u32) -> u64 {
        u64::from(node) + 1
    }

    fn stat(&mut self, node: u32) -> Result<StatInfo, i32> {
        let fs = &self.fs;
        let e = |e| err_status(e, 0);
        let attr = |name: &[u8]| fs.attr_get(node, name).ok().map(|(_, v)| v);
        Ok(StatInfo {
            kind: fileserver::kind_byte(kind_of(fs.kind(node).map_err(e)?)),
            size: fs.size(node).map_err(e)?,
            mtime: fs.mtime(node).map_err(e)?,
            mode: file::attr_u32(attr(file::ATTR_POSIX_MODE)),
            uid: file::attr_u32(attr(file::ATTR_POSIX_UID)),
            gid: file::attr_u32(attr(file::ATTR_POSIX_GID)),
            ino: u64::from(node) + 1,
            dev: VOLUME,
        })
    }

    fn size(&mut self, node: u32) -> Result<u64, i32> {
        self.fs.size(node).map_err(|e| err_status(e, 0))
    }

    fn set_size(&mut self, node: u32, size: u64) -> Result<(), i32> {
        self.live()?;
        if let Some(st) = self.set_size_refusal.take() {
            return Err(st);
        }
        self.fs.set_size(node, size).map_err(|e| err_status(e, 0))
    }

    fn read(
        &mut self,
        _ext: &mut (),
        node: u32,
        offset: u64,
        len: usize,
        out: &mut FVec<u8>,
    ) -> Result<(), i32> {
        let data = self
            .fs
            .read(node, offset, len)
            .map_err(|e| err_status(e, 0))?;
        out.try_extend_from_slice(&data).map_err(|_| -5)
    }

    fn after_read(&mut self, _ext: &mut (), node: u32, offset: u64, n: u64) {
        self.reads_after.push((node, offset, n));
    }

    fn write(&mut self, node: u32, offset: u64, data: &[u8]) -> Result<usize, i32> {
        self.live()?;
        self.fs
            .write(node, offset, data)
            .map_err(|e| err_status(e, 0))
    }

    fn exec_makes_file(&mut self, _node: u32) -> bool {
        !self.kept_files
    }

    fn exec_files(&mut self, _node: u32) -> u32 {
        self.exec_live
    }

    fn writers(&mut self, node: u32) -> u32 {
        self.write_live + self.lent_counts(node).1
    }

    fn take_let_go(&mut self) -> Option<u32> {
        self.let_go.pop()
    }

    fn get_vmo(
        &mut self,
        node: u32,
        _conn_rights: u32,
        _lent: Lent,
        exec: bool,
    ) -> Result<(u64, u64), i32> {
        match self.fs.kind(node) {
            Ok(memfs::Kind::File) => {
                self.exec_live += u32::from(exec);
                let h = if exec { EXEC_HANDLE } else { VMO_HANDLE };
                Ok((h, self.fs.size(node).unwrap_or(0)))
            }
            Ok(_) => Err(status::BAD_REQUEST),
            Err(e) => Err(err_status(e, 0)),
        }
    }

    fn attr_set(&mut self, node: u32, ty: u8, name: &[u8], value: &[u8]) -> Result<(), i32> {
        if self.bare {
            return Err(abi::status::Status::NotSupported.code());
        }
        let Some(ty) = memfs::AttrType::from_code(ty) else {
            return Err(status::BAD_VALUE);
        };
        self.fs
            .attr_set(node, name, ty, value)
            .map_err(|e| err_status(e, name.len()))
    }

    fn attr_get(&mut self, node: u32, name: &[u8], out: &mut FVec<u8>) -> Result<u8, i32> {
        if self.bare {
            return Err(abi::status::Status::NotSupported.code());
        }
        let (ty, v) = self
            .fs
            .attr_get(node, name)
            .map_err(|e| err_status(e, name.len()))?;
        out.try_extend_from_slice(v).map_err(|_| -5)?;
        Ok(ty as u8)
    }

    fn attr_remove(&mut self, node: u32, name: &[u8]) -> Result<(), i32> {
        if self.bare {
            return Err(abi::status::Status::NotSupported.code());
        }
        self.fs
            .attr_remove(node, name)
            .map_err(|e| err_status(e, name.len()))
    }

    fn attr_list(
        &mut self,
        node: u32,
        after: &[u8],
        visit: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<(), i32> {
        if self.bare {
            return Err(abi::status::Status::NotSupported.code());
        }
        let names = self.fs.attr_list(node).map_err(|e| err_status(e, 0))?;
        for n in names.filter(|n| after.is_empty() || *n > after) {
            if !visit(n) {
                break;
            }
        }
        Ok(())
    }

    fn make_index(&mut self, ty: u8, name: &[u8]) -> Result<(), i32> {
        if self.bare {
            return Err(abi::status::Status::NotSupported.code());
        }
        let Some(ty) = memfs::AttrType::from_code(ty) else {
            return Err(status::BAD_VALUE);
        };
        self.fs
            .make_index(name, ty)
            .map_err(|e| err_status(e, name.len()))
    }

    fn query(&mut self, node: u32, q: &file::Query<'_>, reply: &mut QueryReply) -> Result<(), i32> {
        if self.bare {
            return Err(abi::status::Status::NotSupported.code());
        }
        let term = match q.term {
            file::QueryTerm::Eq(v) => memfs::Term::Eq(v),
            file::QueryTerm::Range { lo, hi } => memfs::Term::Range { lo, hi },
        };
        let max = usize::try_from(q.max).unwrap_or(usize::MAX);
        let r = self
            .fs
            .query(
                node,
                q.index,
                &term,
                q.after.map(|(k, id)| (k, id as u32)),
                max,
            )
            .map_err(|e| err_status(e, 0))?;
        let mut taken = 0;
        for h in r.hits.iter() {
            if !reply.hit(&h.key, u64::from(h.id), &h.path) {
                break;
            }
            taken += 1;
        }
        let resume = r
            .resume
            .as_ref()
            .map(|(k, id)| (k.as_slice(), u64::from(*id)));
        let whole = taken == r.hits.len();
        reply.finish(resume.filter(|_| whole), r.more || !whole)
    }
}

pub type Srv = Server<MemBackend, Model>;

/// A reply, decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rep {
    pub txid: u32,
    pub status: i32,
    pub a: u64,
    pub payload: Vec<u8>,
    pub handle: Option<u64>,
}

/// The server with the tree the table's cases run on, and a connection of each kind to it.
///
/// ```text
/// /dir/            (a directory)      /dir/inner  (a file "in")
/// /file            "hello world"      /link  -> "file"     /ro  "ro" (read-only)
/// ```
pub struct Fixture {
    pub srv: Srv,
    pub root: u64,
    /// `/dir` with READ, WRITE, ENUMERATE and CREATE.
    pub dir: u64,
    /// `/dir` with READ only.
    pub dir_r: u64,
    /// `/dir` with WRITE, ENUMERATE and CREATE, not READ.
    pub dir_nr: u64,
    /// `/file` with READ and WRITE; READ only; WRITE only; no right.
    pub file_rw: u64,
    pub file_r: u64,
    pub file_w: u64,
    pub file_none: u64,
    pub ro: u64,
    next_txid: u32,
    next_ch: u64,
}

pub const ALL_BUT_PUBLISH: u32 = pr::READ | pr::WRITE | pr::ENUMERATE | pr::CREATE;

impl Fixture {
    pub fn new() -> Fixture {
        Self::with(MemBackend::new())
    }

    pub fn with(mut b: MemBackend) -> Fixture {
        let dir = b.fs.mkdir(memfs::ROOT, b"dir").unwrap();
        let inner = b.fs.create_file(dir, b"inner").unwrap();
        b.fs.write(inner, 0, b"in").unwrap();
        let file = b.fs.create_file(memfs::ROOT, b"file").unwrap();
        b.fs.write(file, 0, b"hello world").unwrap();
        b.fs.symlink(memfs::ROOT, b"link", b"file", memfs::ROOT)
            .unwrap();
        let ro = b.fs.create_file(memfs::ROOT, b"ro").unwrap();
        b.fs.write(ro, 0, b"ro").unwrap();
        b.fs.set_readonly(ro).unwrap();
        let mut srv = Server::new(b, Model::new());
        let conn = |srv: &mut Srv, node: u32, rights: u32, is_dir: bool| {
            srv.add_conn(
                svc::ROOT,
                100 + u64::from(node) + u64::from(rights) * 1000,
                node,
                rights,
                is_dir,
                (),
            )
            .unwrap()
        };
        let root = conn(&mut srv, memfs::ROOT, pr::ALL, true);
        let dir_w = conn(&mut srv, dir, ALL_BUT_PUBLISH, true);
        let dir_r = conn(&mut srv, dir, pr::READ, true);
        let dir_nr = conn(&mut srv, dir, pr::WRITE | pr::ENUMERATE | pr::CREATE, true);
        let file_rw = conn(&mut srv, file, pr::READ | pr::WRITE, false);
        let file_r = conn(&mut srv, file, pr::READ, false);
        let file_w = conn(&mut srv, file, pr::WRITE, false);
        let file_none = conn(&mut srv, file, 0, false);
        let ro_c = conn(&mut srv, ro, pr::READ, false);
        Fixture {
            srv,
            root,
            dir: dir_w,
            dir_r,
            dir_nr,
            file_rw,
            file_r,
            file_w,
            file_none,
            ro: ro_c,
            next_txid: 1,
            next_ch: 5000,
        }
    }

    /// The handle `channel` will make next.
    pub fn next_channel(&self) -> u64 {
        self.next_ch + 1
    }

    /// A channel number nobody has used.
    pub fn channel(&mut self) -> u64 {
        self.next_ch += 1;
        self.next_ch
    }

    /// Send a request on `key` and take the one reply it brings (`None`: it said nothing).
    #[allow(clippy::too_many_arguments)]
    pub fn call(
        &mut self,
        key: u64,
        op: u16,
        flags: u16,
        rights: u32,
        a: u64,
        b: u64,
        payload: &[u8],
        handle: Option<u64>,
    ) -> Option<Rep> {
        let txid = self.next_txid;
        self.next_txid += 1;
        let msg = file::Request {
            txid,
            op,
            flags,
            rights,
            a,
            b,
            payload,
        }
        .encode()
        .unwrap();
        self.raw(key, &msg, handle)
    }

    /// Send the bytes of a request.
    pub fn raw(&mut self, key: u64, msg: &[u8], handle: Option<u64>) -> Option<Rep> {
        self.srv.link.replies.clear();
        self.srv.request(Req { key, rid: 0 }, msg, handle);
        assert!(
            self.srv.link.replies.len() <= 1,
            "one request, at most one reply: {:?}",
            self.srv.link.replies
        );
        let (_, bytes, handle) = self.srv.link.replies.pop()?;
        let r = file::decode_reply(&bytes).expect("a well-formed reply");
        Some(Rep {
            txid: r.txid,
            status: r.status,
            a: r.a,
            payload: r.payload.to_vec(),
            handle,
        })
    }

    pub fn ok(&mut self, key: u64, op: u16, a: u64, b: u64, payload: &[u8]) -> Rep {
        let r = self
            .call(key, op, 0, 0, a, b, payload, None)
            .expect("a reply");
        assert_eq!(r.status, 0, "op {op}: {r:?}");
        r
    }

    /// Open `path` from `key`; the new connection's key, or the status.
    pub fn open(&mut self, key: u64, path: &str, flags: u16, rights: u32) -> Result<u64, i32> {
        self.open_with_stream(key, path, flags, rights)
            .map(|(key, _)| key)
    }

    /// [`Fixture::open`], and the handle the reply carried (the stream).
    pub fn open_with_stream(
        &mut self,
        key: u64,
        path: &str,
        flags: u16,
        rights: u32,
    ) -> Result<(u64, Option<u64>), i32> {
        let ch = self.channel();
        let before = self.srv.link.conns.len();
        let r = self
            .call(
                key,
                op::OPEN,
                flags,
                rights,
                0,
                0,
                path.as_bytes(),
                Some(ch),
            )
            .expect("a reply");
        if r.status == 0 {
            assert!(
                !self.srv.link.closed_handles.contains(&ch),
                "a good open keeps its endpoint"
            );
            assert_eq!(self.srv.link.conns.len(), before + 1);
            Ok((self.srv.link.last_key, r.handle))
        } else {
            assert_eq!(r.handle, None, "a refused open carries no handle");
            assert!(
                self.srv.link.closed_handles.contains(&ch),
                "a refused open closes its endpoint"
            );
            assert_eq!(self.srv.link.conns.len(), before);
            Err(r.status)
        }
    }

    pub fn names(&mut self, key: u64, cookie: &str, b: u64) -> (Vec<(u8, String)>, u64) {
        let r = self.ok(key, op::READDIR, 0, b, cookie.as_bytes());
        let list = file::decode_entries(&r.payload)
            .unwrap()
            .map(|e| {
                (
                    if e.is_dir {
                        2
                    } else if e.is_link {
                        3
                    } else if e.is_socket {
                        4
                    } else {
                        1
                    },
                    String::from_utf8(e.name.to_vec()).unwrap(),
                )
            })
            .collect();
        (list, r.a)
    }
}
