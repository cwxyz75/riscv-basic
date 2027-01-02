//! The file protocol's request handler, shared by `fsd` and `memfsd` (STR8, T114; S4-SPEC section 7).
//!
//! A [`Server`] owns the **connection table** (through a [`Transport`], which is the runtime's `Core` in a daemon and a model in the host tests) and the
//! whole request match: it decodes a request, checks the connection's rights, dispatches the operation to a [`Backend`] and replies by reply id. What
//! differs between the two servers is the backend's: the tree and its data (`memfs` in memory, `doofs` on a disk), the owners that pay for memory,
//! the page cache and the pager, the clock. Everything the two had in common (the framing, the rights, the open and its undo, the listing, the
//! symlink walk, the account) is here once.
//!
//! **Suspension.** A server whose storage can miss (fsd's block cache) runs a request as an *attempt* ([`Backend::begin`], [`Backend::end`]): a
//! miss says nothing and changes nothing, and the request is run again when what it waits for is here. The handler asks [`Backend::before_reply`]
//! before every reply and before every effect that must not be done twice (a connection added): [`Outcome::Suspend`] says the attempt has missed, and
//! the handler goes on to the end without saying anything. [`Backend::end`] then yields what the attempt waits for; the server keeps the request in
//! its table under a [`Token`] ([`Backend::park`] says which wait it is), stops reading its connection, and [`Server::resume`] runs it again when the
//! backend's event comes. The backend finds a parked request by its token: nothing here walks the parked requests.
//!
//! **Locks (STR13).** `LOCK_OWNER`, `LOCK_RIGHTS`, `LOCK`, `LOCK_WAIT`, `UNLOCK`, `TESTLOCK` and `LOCK_CANCEL` are answered here, over two `filelock` tables: `flock`'s whole-file locks
//! belong to the file connection the request came on, `fcntl`'s ranges to a *lock owner* (a connection of its own, made by `LOCK_OWNER` from the endpoint the request
//! carries, which only lock operations may use and whose closing, by its holder's act or death, releases everything it holds). Nothing waits in the server: a request
//! that must wait is queued and its endpoint is written once, and closed, when the lock is granted.
//!
//! **Allocation.** Only `falloc`'s types: a refused allocation answers `NO_MEMORY` and the server lives on (OD422).
//!
//! **Statuses.** A backend answers with the wire status (`proto::file::status`, or the kernel's `Status::code()`) of the failure, since what a
//! failure is called depends on its storage (`doofs`'s `NO_SPACE` and `IO_ERROR`, `memfs`'s `QUOTA`). The handler adds only the protocol's own:
//! `BAD_REQUEST`, `NOT_DIRECTORY`, `IS_DIRECTORY`, `EXISTS`, `SYMLINK`, and `ACCESS_DENIED` for a right the connection lacks.
#![no_std]
#![forbid(unsafe_code)]

use abi::status::Status;
use falloc::{FMap, FVec, NoMemory, Reserved};
use filelock::{Kind as LockKind, Locks, Range, Refused, Reply as LockReply, Sink};
use proto::file::{self, flags, lock, op, rights as pr, status, StatInfo};
use proto::ldsvc;
use svc::{AccountId, Limits, Refuse};

pub mod memd;
#[cfg(feature = "rt")]
mod rt_link;

/// One request as the runtime read it: its connection and the reply id of the call (0: written, not called). The runtime's own `Req`, field for field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Req {
    pub key: u64,
    pub rid: u64,
}

/// How a reply left, as the runtime says it (`rt::service::Sent`).
#[derive(Debug, PartialEq, Eq)]
pub enum Sent {
    Sent,
    Held,
    Refused,
    Closed,
}

/// What a node is, to the protocol. (`memfsd`'s boot-image files are `File`.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    /// A bound local socket (SKT6): reached with `CONNSOCK`, never opened.
    Socket,
}

/// The kind byte of a `STAT` and an `OPEN` reply (1 file, 2 directory, 3 symlink, 4 socket).
pub const fn kind_byte(k: Kind) -> u8 {
    match k {
        Kind::File => 1,
        Kind::Dir => 2,
        Kind::Symlink => 3,
        Kind::Socket => file::KIND_SOCKET,
    }
}

/// What a connection is for: the ordinary kind, or a **lock owner** (`LOCK_OWNER`), which only lock operations may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Node,
    LockOwner,
    /// A connection to a socket node (`OPEN_NODE`, SKT6): it answers `FSTAT`, the attribute operations and `SYNC`, and nothing else.
    NodeOnly,
    /// A connection of the loader service over a directory (`Server::add_loader`, DL1): it speaks `proto::ldsvc` and nothing of the file protocol.
    Loader,
}

/// What each File the exec form of `GETVMO` makes is charged to the asking account's `held_bytes` (as `procd` charges a rendering's): the kernel counts objects, and
/// a client that keeps the File keeps an object of the server's job. Returned when the kernel says fewer can be left than were charged.
pub const EXEC_FILE_COST: u32 = 1024;

/// The exec Files charged to one account for one node.
struct ExecCharge<N> {
    node: N,
    account: AccountId,
    files: u32,
}

/// What a connection holds of its file's lender (STR17): the server keeps up to two Files of a file's VMO, a **read** lender and a **write** lender, and each
/// connection with READ or WRITE is counted at the one it was answered a duplicate of (the write lender if it has WRITE, else the read lender). The backend
/// raises the count when it answers `open_data` and lowers it when the connection ends (`conn_closed`) or the open fails after that (`unlend`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Lent {
    /// No lender: a directory, the root of an account, a connection with neither READ nor WRITE, a server that lends nothing.
    #[default]
    None,
    /// Counted at the file's read lender.
    Read,
    /// Counted at the file's write lender.
    Write,
}

/// What a connection is bound to. `ext` is the backend's own per-connection state (who pays, where a read goes on).
pub struct Conn<N, E> {
    pub node: N,
    pub rights: u32,
    pub is_dir: bool,
    pub ext: E,
    /// The number the lock tables know this connection by (made by the server; never reused).
    pub lid: u64,
    pub role: Role,
    /// A lock owner's: the koid of the server's end of its channel, which `LOCK_RIGHTS` names it by (0 for any other connection).
    pub koid: u64,
    /// The lender this connection is counted at (STR17), given back to the backend at `conn_closed`.
    pub lent: Lent,
}

impl<N, E> Conn<N, E> {
    /// A connection the server's own wiring makes outside `Server::add_conn` (a listener, a policy channel): it has no rights, so it never locks, and its lock identity
    /// (0) is no connection's that does.
    pub fn plain(node: N, rights: u32, is_dir: bool, ext: E) -> Conn<N, E> {
        Conn {
            node,
            rights,
            is_dir,
            ext,
            lid: 0,
            role: Role::Node,
            koid: 0,
            lent: Lent::None,
        }
    }
}

/// Whether the attempt goes on or has missed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Say it, do it: from here the attempt is not run again.
    Proceed,
    /// The attempt has missed: say nothing and change nothing; the request is run again.
    Suspend,
}

/// Names a parked request. The server makes it (one per request, kept across its runs) and the backend keeps it with what the request waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Token(pub u64);

/// A run count at which no backend lets an attempt miss: a request that could not be kept waits for its storage where it stands.
pub const NEVER_MISS: u32 = u32::MAX - 1;

/// The reply of a `QUERY`, which the backend fills as it searches: each hit goes straight into it, and nothing is collected (FA7).
pub struct QueryReply {
    out: FVec<u8>,
    hits: u64,
    /// The `a` of the reply, once [`QueryReply::finish`] has been called.
    a: Option<u64>,
    full: bool,
    refused: bool,
}

impl QueryReply {
    /// The most bytes of a reply in all.
    const MAX: usize = file::REPLY_HEADER + file::MAX_IO;

    fn new(out: FVec<u8>) -> QueryReply {
        QueryReply {
            out,
            hits: 0,
            a: None,
            full: false,
            refused: false,
        }
    }

    /// Add a hit. `false`: it is not in the reply (the reply is full, or there was no memory for it), and the search is to stop.
    pub fn hit(&mut self, key: &[u8], id: u64, path: &[u8]) -> bool {
        match file::push_hit(&mut self.out, Self::MAX, key, id, path) {
            Ok(true) => {
                self.hits += 1;
                true
            }
            Ok(false) => {
                self.full = true;
                false
            }
            Err(_) => {
                self.refused = true;
                false
            }
        }
    }

    /// The search is over: `more` if it has more than it gave, `resume` the `(key, id)` to ask again after. The record is left out if it does not
    /// fit behind the hits: the last of them is then the cursor. A single hit too long for any reply is `TooBig` (not `more` for ever, T117 11).
    pub fn finish(&mut self, resume: Option<(&[u8], u64)>, more: bool) -> Result<(), i32> {
        if self.refused {
            return Err(no_memory());
        }
        if self.full && self.hits == 0 {
            return Err(Status::TooBig.code());
        }
        let mut a = u64::from(more || self.full) * file::query_reply::MORE;
        if let Some(r) = resume {
            if file::push_resume(&mut self.out, Self::MAX, r).map_err(nm)? {
                a |= file::query_reply::RESUME | file::query_reply::MORE;
            }
        }
        self.a = Some(a);
        Ok(())
    }
}

/// The part of the runtime's connection table the handler uses. A daemon's is `rt::service::Core` (feature `rt`); the host tests' is a model.
pub trait Transport<C> {
    fn conn(&self, key: u64) -> Option<&C>;
    fn conn_mut(&mut self, key: u64) -> Option<&mut C>;
    fn account_of(&self, key: u64) -> Option<AccountId>;
    /// Would a connection be admitted to `account`? `NoMemory` if the heap cannot grow by one.
    fn admit(&mut self, account: AccountId) -> Result<(), Refuse>;
    fn open_account(&mut self, parent: AccountId, limits: Limits) -> Result<AccountId, Refuse>;
    fn close_account(&mut self, account: AccountId);
    /// Charge `bytes` to the account's (and its parents') `held_bytes`, and return them.
    fn charge_held(&mut self, account: AccountId, bytes: u32) -> Result<(), Refuse>;
    fn release_held(&mut self, account: AccountId, bytes: u32);
    /// Serve `ch` as a connection. On a refusal the state is dropped and the handle stays the caller's.
    fn try_add_conn(&mut self, ch: u64, account: AccountId, conn: C) -> Result<u64, Refuse>;
    fn close_conn(&mut self, key: u64);
    /// Has the client's end of connection `key`'s channel closed, with nothing left to read (the close may not have been taken yet)?
    fn peer_closed(&mut self, key: u64) -> bool;
    /// A connection that ended, its state handed back (`None`: none left).
    fn pop_closed(&mut self) -> Option<C>;
    fn reply(&mut self, rq: Req, bytes: FVec<u8>, handle: Option<u64>) -> Sent;
    /// [`Transport::reply`] of bytes on the caller's stack, for a server with no memory for a reply: it is written from where it is if no copy can be had.
    fn reply_copy(&mut self, rq: Req, bytes: &[u8], handle: Option<u64>) -> Sent;
    fn close_handle(&mut self, handle: u64);
    /// A lock wait is over: write one message of one byte on the channel end `handle` (a waiter's) and close it. `false`: nothing was written, because the other
    /// end has gone, or `handle` is not a channel that takes it (the handle is closed either way).
    fn notify(&mut self, handle: u64) -> bool;
    /// The koid of the object `handle` names and of its peer (0: none, or not a handle).
    fn koids(&mut self, handle: u64) -> (u64, u64);
    /// Stop reading `key`: its request is parked.
    fn park(&mut self, key: u64);
    /// Read `key` again: its parked request is done.
    fn resume(&mut self, key: u64);
}

/// What a server supplies: its tree and its data. Every method answers with a wire status on failure (see the crate's documentation).
///
/// The methods with a body are optional. An operation a server does not have answers `NOT_SUPPORTED`.
pub trait Backend {
    /// A node of the tree.
    type Node: Copy + Ord;
    /// What a connection keeps for the backend. `Copy`: the handler keeps a copy to give back what `child_ext` took when a connection is refused.
    type Ext: Copy;
    /// What an attempt that missed waits for (given back to [`Backend::park`]).
    type Wait;

    // ---- the attempt ----

    /// An attempt at a request begins; `runs` is how often it has been run (at least [`NEVER_MISS`]: it must not miss).
    fn begin(&mut self, _runs: u32) {}
    /// The attempt ends. `Some`: it missed, so what it did counts for nothing and the request is to be run again, when what is waited for is here.
    fn end(&mut self, _runs: u32) -> Option<Self::Wait> {
        None
    }
    /// The server kept the request that missed under `token`: the backend keeps the wait with it, and says (to its own loop) when it is over.
    fn park(&mut self, _token: Token, _wait: Self::Wait) {}
    /// Before a reply is made, and before an effect that must not be done twice: [`Outcome::Suspend`] if the attempt has missed.
    fn before_reply(&mut self) -> Outcome {
        Outcome::Proceed
    }
    /// Has the attempt missed? (The endpoint of a request that will be run again stays open.)
    fn missed(&mut self) -> bool {
        false
    }
    /// A request from a connection with `ext` starts (file times are the time of the change; the memory this request makes is the owner's).
    fn start_request(&mut self, _ext: &Self::Ext) {}
    /// Something under `node` may be about to change: a commit is due. (`attr_set` and `make_index` call their own, after checking their type.)
    fn changed(&mut self, _node: Self::Node) {}

    // ---- connections ----

    /// The state of a connection made from one with `parent` (an `OPEN`, a `CLONE`), or from an `ACCOUNT` request (`account_file_bytes`: its `c`, the
    /// file bytes of the new account). It owns what it took (a reference to an owner) until [`Backend::conn_closed`] or [`Backend::drop_ext`].
    fn child_ext(
        &mut self,
        parent: &Self::Ext,
        account_file_bytes: Option<u32>,
    ) -> Result<Self::Ext, i32>;
    /// A state made by `child_ext` that no connection took.
    fn drop_ext(&mut self, _ext: Self::Ext) {}
    /// A connection to `node` is about to be made: hold what it needs of the node. A refusal fails the connection with nothing held.
    fn conn_added(&mut self, _node: Self::Node) -> Result<(), i32> {
        Ok(())
    }
    /// The connection [`Backend::conn_added`] held `node` for was not made: let it go. Allocates nothing.
    fn conn_unadded(&mut self, _node: Self::Node) {}
    /// A connection ended: release what it held.
    fn conn_closed(&mut self, conn: Conn<Self::Node, Self::Ext>);

    // ---- the tree ----

    fn kind(&mut self, node: Self::Node) -> Result<Kind, i32>;
    fn lookup(&mut self, dir: Self::Node, name: &[u8]) -> Result<Self::Node, i32>;
    /// The node at `comps` below `root`.
    fn walk(&mut self, root: Self::Node, comps: &[&[u8]]) -> Result<Self::Node, i32>;
    /// Append a symlink's target to `out`.
    fn read_link(&mut self, node: Self::Node, out: &mut FVec<u8>) -> Result<(), i32>;
    fn create_file(&mut self, dir: Self::Node, name: &[u8]) -> Result<Self::Node, i32>;
    fn mkdir(&mut self, dir: Self::Node, name: &[u8]) -> Result<(), i32>;
    fn unlink(&mut self, dir: Self::Node, name: &[u8]) -> Result<(), i32>;
    /// Take back the file `node`, made as `name` in `dir` by an open that is now refused: it must not linger. Memory is often what ran out, so a
    /// server whose unlink asks for some keeps the name and does it later.
    fn uncreate(&mut self, dir: Self::Node, name: &[u8], _node: Self::Node) {
        let _ = self.unlink(dir, name);
    }
    /// Move `from/from_name` to `to/to_name` (`exclusive`: the target name must be free). `root` is the connection's node: a symlink may not
    /// land where its target would climb above it.
    fn rename(
        &mut self,
        root: Self::Node,
        from: Self::Node,
        from_name: &[u8],
        to: Self::Node,
        to_name: &[u8],
        exclusive: bool,
    ) -> Result<(), i32>;
    /// Make a symlink `name` to `target` in `dir`; `root` is the connection's node (the target may not climb above it).
    fn symlink(
        &mut self,
        root: Self::Node,
        dir: Self::Node,
        name: &[u8],
        target: &[u8],
    ) -> Result<(), i32>;
    /// Read-only nodes never grant WRITE or CREATE.
    fn is_readonly(&mut self, node: Self::Node) -> Result<bool, i32>;
    /// The entries of `dir` after `cookie` (the last name the client saw), at most `max` of them, in order; `visit` says whether to go on.
    ///
    /// `visit` takes the entry's name, kind and **node id** (what `stat` says as `ino`).
    fn read_dir(
        &mut self,
        dir: Self::Node,
        cookie: Option<&[u8]>,
        max: usize,
        visit: &mut dyn FnMut(&[u8], Kind, u64) -> bool,
    ) -> Result<(), i32>;
    /// What `STAT` says: its `ino` and `dev` are the node id and the volume's id (STR13).
    fn stat(&mut self, node: Self::Node) -> Result<StatInfo, i32>;
    /// The node's id, which no other live node of this server has: `stat`'s `ino`, `read_dir`'s entries' ids and what the lock tables name a file by. Never misses.
    fn node_id(&mut self, node: Self::Node) -> u64;

    // ---- data ----

    fn size(&mut self, node: Self::Node) -> Result<u64, i32>;
    fn set_size(&mut self, node: Self::Node, size: u64) -> Result<(), i32>;
    /// Append up to `len` bytes of `node` from `offset` to `out` (a reply being built: its header is there already).
    fn read(
        &mut self,
        ext: &mut Self::Ext,
        node: Self::Node,
        offset: u64,
        len: usize,
        out: &mut FVec<u8>,
    ) -> Result<(), i32>;
    /// A read of `n` bytes at `offset` was answered.
    fn after_read(&mut self, _ext: &mut Self::Ext, _node: Self::Node, _offset: u64, _n: u64) {}
    fn write(&mut self, node: Self::Node, offset: u64, data: &[u8]) -> Result<usize, i32>;
    /// Make everything so far durable (memory has nothing to commit).
    fn sync(&mut self, _node: Self::Node) -> Result<(), i32> {
        Ok(())
    }
    /// `MAKE_ROOM` (STR10, OD451): make a write of `length` bytes from `offset` ([`file::room::AT_END`]: the file's end) possible; `why` is [`file::room::BUDGET`] or [`file::room::QUOTA`]. `Now`: the answer, at
    /// once (a server with nothing waiting: everything is allowed and nothing was written back). `Later`: the backend keeps `rq` and `txid` and answers through [`Server::room_done`] when it has made
    /// room, serving others meanwhile. Called once per request, never in an attempt that will be run again.
    #[allow(clippy::too_many_arguments)]
    fn make_room(
        &mut self,
        _node: Self::Node,
        _rq: Req,
        _txid: u32,
        _offset: u64,
        length: u64,
        _why: u16,
    ) -> Result<Room, i32> {
        Ok(Room::Now(file::room::Answer {
            allowed: length,
            written: 0,
        }))
    }
    /// A File over the file's VMO that reads and maps (writes, for a connection that may): and the file's length. `lent` is the lender the connection is counted at
    /// (`open_data`): a server that keeps lenders answers a duplicate of that one, so that the call makes no object (STR17). `exec` (the exec form, OD423; the handler
    /// has checked the connection's EXECUTE): the File has EXECUTE and never WRITE.
    fn get_vmo(
        &mut self,
        node: Self::Node,
        conn_rights: u32,
        lent: Lent,
        exec: bool,
    ) -> Result<(u64, u64), i32>;
    /// Does the exec form of `get_vmo` on `node` make a File of its own (which the handler then charges to the asking account, [`EXEC_FILE_COST`])?
    fn exec_makes_file(&mut self, _node: Self::Node) -> bool {
        false
    }
    /// An upper bound of the Files with EXECUTE of `node` that are still held (the kernel's `exec_out` of the file's VMO, its executable mappings included; 0 when there is
    /// none): the charges of those that have gone are returned by it, and a file that has one is not written (OD426).
    fn exec_files(&mut self, _node: Self::Node) -> u32 {
        0
    }
    /// The kernel's count of the holders that can write `node`'s bytes (`write_out` of the file's VMO: the write lender, streams, Files and mappings; 0 when there is none).
    fn writers(&mut self, _node: Self::Node) -> u32 {
        0
    }
    /// A node the backend has let go (its last holder went, so no exec File of it is left), one for each call until `None`: the charges of
    /// its exec Files are returned. A backend that could not note one leaves it to [`Server::sweep_exec`].
    fn take_let_go(&mut self) -> Option<Self::Node> {
        None
    }
    /// What the reply of `OPEN` and `CLONE` carries for a regular file that was just opened or cloned (STR17): **the handle the client makes its stream from**, a duplicate
    /// of the file's lender (a File of its VMO) with READ if the connection has READ and WRITE if it has WRITE, and the lender the connection is counted at. `rights` are the
    /// connection's, `append` says the open asked for APPEND (a flag of the stream, which the client sets). The client makes the stream, in its own job, and closes the handle:
    /// the server makes no object for the open and holds no job of the client's. `Ok(None)`: this server stores no data in a way a stream can name (the client reads and
    /// writes by message). A refusal fails the open before any connection is made. The backend has raised the lender's count when it answers: the handler gives it back
    /// through [`Backend::unlend`] if the open fails after that, and through [`Backend::conn_closed`] (the connection's `lent`) when the connection ends. Called once per open,
    /// with the effects of an open that must not be done twice: never in an attempt that will be run again.
    fn open_data(
        &mut self,
        _ext: &Self::Ext,
        _node: Self::Node,
        _rights: u32,
        _append: bool,
    ) -> Result<Option<(u64, Lent)>, i32> {
        Ok(None)
    }
    /// An open that [`Backend::open_data`] answered did not make its connection (or truncated and failed): the lender's count goes back down, as `conn_closed` does.
    fn unlend(&mut self, _node: Self::Node, _lent: Lent) {}
    // ---- socket nodes (SKT6, OD434; a server that cannot hold a channel keeps these defaults) ----

    /// `MKSOCK`: make the socket node `name` in `dir` with the permission bits `mode`, of type `ty` (`proto::file::sock`), holding `handle`, the write end of the socket's channel
    /// that the request carried. `with_owner`: the node goes when the owner's end of the channel closes (the backend watches the handle for PEER_CLOSED). On success the backend
    /// keeps the handle, and gives it back through [`Backend::dead_handle`] when the node goes; on a failure the handle is still the caller's (the handler closes it).
    fn mksock(
        &mut self,
        _dir: Self::Node,
        _name: &[u8],
        _mode: u32,
        _ty: u8,
        _with_owner: bool,
        _handle: u64,
    ) -> Result<(), i32> {
        Err(Status::NotSupported.code())
    }
    /// `CONNSOCK`: the type of the socket node `node` and a duplicate of its handle with the rights `CONNSOCK` promises (WRITE, WAIT, INSPECT, SIGNAL_PEER, TRANSFER, DUPLICATE).
    /// `IS_DIRECTORY` for a directory, `BAD_REQUEST` for any other node that is not a socket.
    fn connsock(&mut self, _node: Self::Node) -> Result<(u8, u64), i32> {
        Err(Status::NotSupported.code())
    }
    /// A handle of a socket node that has gone, for the handler to close (one at a time; `None`: none). Asked after every request that ran to its end.
    fn dead_handle(&mut self) -> Option<u64> {
        None
    }

    /// Has this server given (or does it give) streams for `node`? If so `READ` and `WRITE` of it answer NOT_SUPPORTED (S4-SPEC section 7, as amended 2026-12-20).
    fn by_stream(&mut self, _node: Self::Node) -> bool {
        false
    }

    // ---- attributes and queries (a server without them says NOT_SUPPORTED) ----

    fn attr_set(
        &mut self,
        _node: Self::Node,
        _ty: u8,
        _name: &[u8],
        _value: &[u8],
    ) -> Result<(), i32> {
        Err(Status::NotSupported.code())
    }
    /// Append the value to `out`; the type code is the result.
    fn attr_get(
        &mut self,
        _node: Self::Node,
        _name: &[u8],
        _out: &mut FVec<u8>,
    ) -> Result<u8, i32> {
        Err(Status::NotSupported.code())
    }
    fn attr_remove(&mut self, _node: Self::Node, _name: &[u8]) -> Result<(), i32> {
        Err(Status::NotSupported.code())
    }
    /// The names of `node`'s attributes after `after` (empty: all), in order; `visit` says whether to go on.
    fn attr_list(
        &mut self,
        _node: Self::Node,
        _after: &[u8],
        _visit: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<(), i32> {
        Err(Status::NotSupported.code())
    }
    fn make_index(&mut self, _ty: u8, _name: &[u8]) -> Result<(), i32> {
        Err(Status::NotSupported.code())
    }
    /// Run `q` below `node`, each hit into `reply` as it is found, and [`QueryReply::finish`] it.
    fn query(
        &mut self,
        _node: Self::Node,
        _q: &file::Query<'_>,
        _reply: &mut QueryReply,
    ) -> Result<(), i32> {
        Err(Status::NotSupported.code())
    }
}

/// What [`Backend::make_room`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Room {
    /// The answer, to send now.
    Now(file::room::Answer),
    /// The backend kept the request: it answers through [`Server::room_done`].
    Later,
}

/// A request kept while the backend waits for its storage.
struct Parked {
    rq: Req,
    msg: FVec<u8>,
    handle: Option<u64>,
    /// How often it has been run.
    runs: u32,
}

/// An open's internal flag (above `flags::ALL`, which the wire caps): the open is `OPEN_NODE` and may name a socket node.
const NODE_ONLY: u16 = 1 << 8;

/// The file protocol over a backend and a transport.
pub struct Server<B: Backend, T: Transport<Conn<B::Node, B::Ext>>> {
    pub backend: B,
    pub link: T,
    /// A walk met a symlink: (components consumed, target text) for the reply (`status::SYMLINK`).
    link_stop: Option<(usize, FVec<u8>)>,
    parked: FMap<u64, Parked>,
    next_token: u64,
    /// An open that failed after its connection was made has ended that connection, and with it the endpoint: the handler must not close it again.
    endpoint_ended: bool,
    /// The range locks (`fcntl`'s: owners are lock-owner connections, found circles refused) and the whole-file locks (`flock`'s: owners are file connections).
    plocks: Locks,
    flocks: Locks,
    next_lid: u64,
    /// The lock owners by the koid of the server's end of their channel, for `LOCK_RIGHTS`: value is the connection's key.
    owner_keys: FMap<u64, u64>,
    /// A reply buffer made ahead (OOM1): every small reply (a status, a `STAT`) is built in it, so that a server whose heap is full still answers what keeps
    /// nothing. Refilled after each use when the heap has room, and before the next.
    spare: Option<FVec<u8>>,
    /// The exec Files charged and not yet returned ([`Server::sweep_exec`]).
    exec_charges: FVec<ExecCharge<B::Node>>,
    /// The connections counted at a write lender (their node and lock identity to their key), so that those whose client has closed can be found before a file is said to be
    /// open for writing ([`Server::reap_writers`]).
    write_conns: FMap<(B::Node, u64), u64>,
}

/// The size of the spare reply buffer: the biggest reply it serves is a `STAT`'s (header and attributes).
const SPARE_REPLY: usize = file::REPLY_HEADER + file::STAT_PAYLOAD;

/// How many path components a `STAT` keeps on the stack (a longer path takes the heap, and is refused for want of it like any request that needs memory).
const STACK_COMPONENTS: usize = 16;

/// The validated components of `path`, kept on the stack when there are at most [`STACK_COMPONENTS`] of them, and given to `f`.
fn with_components<'p, R>(path: &'p [u8], f: impl FnOnce(Result<&[&'p [u8]], i32>) -> R) -> R {
    let parts = match file::split_path(path) {
        Ok(p) => p,
        Err(e) => return f(Err(file::path_status(e))),
    };
    if parts.len() > STACK_COMPONENTS {
        return match components(path) {
            Ok(list) => f(Ok(&list)),
            Err(e) => f(Err(e)),
        };
    }
    let mut stack: [&[u8]; STACK_COMPONENTS] = [&[]; STACK_COMPONENTS];
    let mut n = 0;
    for c in parts {
        stack[n] = c;
        n += 1;
    }
    f(Ok(&stack[..n]))
}

/// What the lock tables tell the transport: a granted request's waiter is written and closed, a request that ends otherwise has its endpoint closed.
struct LinkSink<'a, C, T>(&'a mut T, core::marker::PhantomData<C>);

impl<'a, C, T> LinkSink<'a, C, T> {
    fn of(link: &'a mut T) -> LinkSink<'a, C, T> {
        LinkSink(link, core::marker::PhantomData)
    }
}

impl<C, T: Transport<C>> Sink for LinkSink<'_, C, T> {
    fn granted(&mut self, tag: u64) -> bool {
        self.0.notify(tag)
    }
    fn dropped(&mut self, tag: u64) {
        self.0.close_handle(tag);
    }
}

/// The range `a..b` of a lock request, or `None` if it is empty.
fn lock_range(a: u64, b: u64) -> Option<Range> {
    Range::new(a, b)
}

/// The rights of a new account's root (`ACCOUNT`): the request's, no more than the connection's, or, with `SAME_RIGHTS`, the connection's own.
pub fn account_rights(flags: u16, asked: u32, conn: u32) -> Result<u32, i32> {
    match flags {
        0 if asked & !conn == 0 => Ok(asked),
        0 => Err(Status::AccessDenied.code()),
        file::account::SAME_RIGHTS if asked != 0 => Err(status::BAD_REQUEST),
        file::account::SAME_RIGHTS if conn == 0 => Err(Status::AccessDenied.code()),
        file::account::SAME_RIGHTS => Ok(conn),
        _ => Err(status::BAD_REQUEST),
    }
}

/// The kind of a lock request (its payload's one byte).
fn lock_kind(payload: &[u8]) -> Option<LockKind> {
    match payload {
        [lock::SHARED] => Some(LockKind::Shared),
        [lock::EXCLUSIVE] => Some(LockKind::Exclusive),
        _ => None,
    }
}

const fn no_memory() -> i32 {
    Status::NoMemory.code()
}

fn nm(_: NoMemory) -> i32 {
    no_memory()
}

/// The validated components of `path`, or the protocol's status for it (`NO_MEMORY` when the list does not fit the heap).
pub fn components(path: &[u8]) -> Result<FVec<&[u8]>, i32> {
    let parts = file::split_path(path).map_err(file::path_status)?;
    let mut list: FVec<&[u8]> = FVec::try_with_capacity(parts.len()).map_err(nm)?;
    list.try_extend(parts).map_err(nm)?;
    Ok(list)
}

/// The libraries a loader connection serves: the entries of its directory (`Server::add_loader`).
struct Directory<'a, B: Backend, T: Transport<Conn<B::Node, B::Ext>>> {
    server: &'a mut Server<B, T>,
    account: Option<AccountId>,
    dir: B::Node,
    ext: B::Ext,
}

impl<B: Backend, T: Transport<Conn<B::Node, B::Ext>>> ldsvc::Libraries for Directory<'_, B, T> {
    fn load(&mut self, name: &[u8]) -> Result<ldsvc::Image, i32> {
        let lost = |st: i32| {
            if st == no_memory() {
                ldsvc::status::NO_MEMORY
            } else {
                ldsvc::status::NOT_FOUND
            }
        };
        let b = &mut self.server.backend;
        let node = b.lookup(self.dir, name).map_err(lost)?;
        // (a File the backend keeps, and only that: nothing is made for a request of a loader connection, so nothing is charged)
        if b.kind(node).map_err(lost)? != Kind::File || b.exec_makes_file(node) {
            return Err(ldsvc::status::NOT_FOUND);
        }
        let (handle, len) = b
            .get_vmo(node, pr::READ | pr::EXECUTE, Lent::None, true)
            .map_err(lost)?;
        if len == 0 {
            self.server.link.close_handle(handle);
            return Err(ldsvc::status::NOT_FOUND);
        }
        Ok(ldsvc::Image {
            handle,
            offset: 0,
            len,
        })
    }

    fn connect(&mut self, end: u64) -> Result<(), i32> {
        let refused = |server: &mut Server<B, T>, st: i32| {
            // (the end of a request that will be run again stays)
            if !server.backend.missed() {
                server.link.close_handle(end);
            }
            Err(st)
        };
        let Some(account) = self.account else {
            return refused(self.server, ldsvc::status::BAD_REQUEST);
        };
        // (the connection limit and the heap first, as for an open: a refused connection has made nothing)
        if self.server.link.admit(account).is_err() {
            return refused(self.server, ldsvc::status::NO_MEMORY);
        }
        let Ok(ext) = self.server.backend.child_ext(&self.ext, None) else {
            return refused(self.server, ldsvc::status::NO_MEMORY);
        };
        match self.server.add_loader(account, end, self.dir, ext) {
            Ok(_) => Ok(()),
            Err(e) => {
                self.server.backend.drop_ext(ext);
                let st = match e {
                    Refuse::Invalid => ldsvc::status::BAD_REQUEST,
                    _ => ldsvc::status::NO_MEMORY,
                };
                refused(self.server, st)
            }
        }
    }

    fn close(&mut self, handle: u64) {
        self.server.link.close_handle(handle);
    }
}

/// A split path is never empty; a path that is would be the caller's bad request.
fn split_last<'a, 'p>(comps: &'a [&'p [u8]]) -> Result<(&'a &'p [u8], &'a [&'p [u8]]), i32> {
    comps.split_last().ok_or(status::BAD_REQUEST)
}

impl<B: Backend, T: Transport<Conn<B::Node, B::Ext>>> Server<B, T> {
    pub fn new(backend: B, link: T) -> Self {
        Server {
            backend,
            link,
            link_stop: None,
            parked: FMap::new(),
            next_token: 0,
            endpoint_ended: false,
            plocks: Locks::new(lock::OWNER_LIMIT, true),
            flocks: Locks::new(lock::OWNER_LIMIT, false),
            next_lid: 0,
            owner_keys: FMap::new(),
            spare: FVec::try_with_capacity(SPARE_REPLY).ok(),
            exec_charges: FVec::new(),
            write_conns: FMap::new(),
        }
    }

    /// Mix something a client cannot know (the clock) into the lock tables' index priorities (`filelock::Locks::seed`).
    /// How many lock owners `LOCK_RIGHTS` can name (a test's view: it falls as owners close).
    pub fn lock_owner_keys(&self) -> usize {
        self.owner_keys.len()
    }

    pub fn seed_locks(&mut self, s: u64) {
        self.plocks.seed(s);
        self.flocks.seed(s.rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15);
    }

    /// How many requests are parked.
    pub fn parked(&self) -> usize {
        self.parked.len()
    }

    /// Serve `ch` as a connection to `node` (the service channel: the root, with every right). `ext` is the state `child_ext` would have made.
    pub fn add_conn(
        &mut self,
        account: AccountId,
        ch: u64,
        node: B::Node,
        rights: u32,
        is_dir: bool,
        ext: B::Ext,
    ) -> Result<u64, Refuse> {
        self.try_conn(account, ch, node, rights, is_dir, ext)
            .map_err(|st| match st {
                st if st == no_memory() => Refuse::NoMemory,
                status::QUOTA => Refuse::Quota,
                _ => Refuse::Invalid,
            })
    }

    /// Serve `ch` as a connection of the loader service ([`proto::ldsvc`], DL1) over the directory `dir`: `Load` answers the exec form of a file that is
    /// an entry of `dir` and whose File the backend keeps (one for which nothing is made), and `Clone` serves one more such connection, in the same account.
    pub fn add_loader(
        &mut self,
        account: AccountId,
        ch: u64,
        dir: B::Node,
        ext: B::Ext,
    ) -> Result<u64, Refuse> {
        let key = self.add_conn(account, ch, dir, 0, true, ext)?;
        if let Some(c) = self.link.conn_mut(key) {
            c.role = Role::Loader;
        }
        Ok(key)
    }

    /// One request of a loader connection on `dir`.
    fn loader_request(
        &mut self,
        rq: Req,
        msg: &[u8],
        handle: Option<u64>,
        dir: B::Node,
        ext: B::Ext,
    ) {
        let account = self.link.account_of(rq.key);
        let mut libs = Directory {
            server: self,
            account,
            dir,
            ext,
        };
        match ldsvc::answer(&mut libs, msg, handle) {
            Some(a) => {
                // (a miss says nothing and closes what the reply would have carried: the request is run again)
                if self.backend.before_reply() == Outcome::Suspend {
                    if let Some(h) = a.handle {
                        self.link.close_handle(h);
                    }
                } else if self.link.reply_copy(rq, &a.bytes, a.handle) == Sent::Closed {
                    self.release_closed();
                }
            }
            None => self.close_conn(rq.key),
        }
    }

    /// [`Server::add_conn`], refused with the status a reply would carry.
    fn try_conn(
        &mut self,
        account: AccountId,
        ch: u64,
        node: B::Node,
        rights: u32,
        is_dir: bool,
        ext: B::Ext,
    ) -> Result<u64, i32> {
        // (a connection made is not made again)
        if self.backend.before_reply() == Outcome::Suspend {
            return Err(status::BAD_REQUEST);
        }
        // (held first: a connection that is made has its node)
        self.backend.conn_added(node)?;
        self.next_lid += 1;
        let added = self.link.try_add_conn(
            ch,
            account,
            Conn {
                node,
                rights,
                is_dir,
                ext,
                lid: self.next_lid,
                role: Role::Node,
                koid: 0,
                lent: Lent::None,
            },
        );
        added.map_err(|e| {
            self.backend.conn_unadded(node);
            match e {
                Refuse::NoMemory => no_memory(),
                Refuse::Quota => status::QUOTA,
                // not something the port can watch (an event or a VMO passed as the "endpoint")
                _ => status::BAD_REQUEST,
            }
        })
    }

    /// `add_conn` for a connection counted at `lent` (an open that `open_data` answered): the connection keeps it for `conn_closed`.
    #[allow(clippy::too_many_arguments)]
    fn add_conn_lent(
        &mut self,
        account: AccountId,
        ch: u64,
        node: B::Node,
        rights: u32,
        is_dir: bool,
        ext: B::Ext,
        lent: Lent,
    ) -> Result<u64, i32> {
        let key = self.try_conn(account, ch, node, rights, is_dir, ext)?;
        if let Some(c) = self.link.conn_mut(key) {
            c.lent = lent;
            if lent == Lent::Write {
                self.write_conns
                    .insert_reserved((node, c.lid), key)
                    .map(drop)
                    .reserved();
            }
        }
        Ok(key)
    }

    /// A connection that the transport ended is handed over (the runtime's `Service::closed`).
    pub fn closed(&mut self, conn: Conn<B::Node, B::Ext>) {
        self.release_locks(&conn);
        self.backend.conn_closed(conn);
    }

    /// What a connection that ended held in the lock tables goes, and what that lets others have is granted.
    fn release_locks(&mut self, c: &Conn<B::Node, B::Ext>) {
        if c.lent == Lent::Write {
            self.write_conns.remove(&(c.node, c.lid));
        }
        let mut sink = LinkSink::of(&mut self.link);
        match c.role {
            Role::LockOwner => {
                self.owner_keys.remove(&c.koid);
                self.plocks.drop_owner(c.lid, &mut sink)
            }
            Role::Node | Role::NodeOnly | Role::Loader => self.flocks.drop_owner(c.lid, &mut sink),
        }
    }

    /// End a connection and release what it held.
    pub fn close_conn(&mut self, key: u64) {
        self.link.close_conn(key);
        self.release_closed();
    }

    /// Release what the connections that ended held.
    pub fn release_closed(&mut self) {
        while let Some(c) = self.link.pop_closed() {
            self.release_locks(&c);
            self.backend.conn_closed(c);
        }
    }

    /// A writer's close is on the port, and may be taken after a request its client sent once it had closed. So before the exec form of `GETVMO` looks at the count of
    /// writers (OD426), the connections that have ended are handed back, and the write connections of `node` whose client has gone are ended. One call of the kernel when
    /// nothing writes the file; else one for each write connection of it.
    fn reap_writers(&mut self, node: B::Node) {
        if self.backend.writers(node) == 0 {
            return;
        }
        self.release_closed();
        let mut from = 0;
        while let Some((&(n, lid), &key)) = self.write_conns.range((node, from)..).next() {
            if n != node {
                break;
            }
            from = lid + 1;
            if self.link.peer_closed(key) {
                self.close_conn(key);
            }
        }
        self.close_dead_sockets();
    }

    /// The answer of a `MAKE_ROOM` the backend kept ([`Room::Later`]): the figures, or the status that ended it. A connection that has gone is not answered.
    pub fn room_done(&mut self, rq: Req, txid: u32, r: Result<file::room::Answer, i32>) {
        match r {
            Ok(a) => {
                let (allowed, written) = a.encode();
                self.send(rq, txid, 0, allowed, &written, None);
            }
            Err(st) => self.fail(rq, txid, st),
        }
    }

    /// One request arrived on connection `rq.key` (the runtime's `Service::request`), with the handle that came with it: this takes the handle.
    pub fn request(&mut self, rq: Req, msg: &[u8], handle: Option<u64>) {
        // (ahead of the attempt: ending a connection is not a thing an attempt that misses may run again)
        // (only a connection that may ask for the exec form: READ and EXECUTE)
        let may_run = pr::READ | pr::EXECUTE;
        if let Some(node) = self
            .link
            .conn(rq.key)
            .filter(|c| c.rights & may_run == may_run)
            .map(|c| c.node)
        {
            if file::decode_request(msg)
                .is_ok_and(|r| r.op == op::GETVMO && r.flags & file::getvmo::EXEC != 0)
            {
                self.reap_writers(node);
            }
        }
        if let Some(wait) = self.attempt(rq, msg, handle, 0) {
            self.keep(rq, msg, handle, wait, 1);
        }
    }

    /// Run again the request parked under `token`, whose wait is over. (A request whose connection has gone is dropped, its handle closed.)
    pub fn resume(&mut self, token: Token) {
        let Some(mut p) = self.parked.remove(&token.0) else {
            return;
        };
        if self.link.conn(p.rq.key).is_none() {
            if let Some(h) = p.handle {
                self.link.close_handle(h);
            }
            return;
        }
        match self.attempt(p.rq, &p.msg, p.handle, p.runs) {
            None => self.link.resume(p.rq.key),
            Some(wait) => {
                // (the slot it left is made again before it is taken: a refusal here is the one no-memory case below)
                p.runs += 1;
                match self.parked.reserve(1) {
                    Ok(()) => {
                        self.backend.park(token, wait);
                        let _ = self.parked.insert_reserved(token.0, p);
                    }
                    Err(_) => {
                        let (rq, handle) = (p.rq, p.handle);
                        let _ = self.attempt(rq, &p.msg, handle, NEVER_MISS);
                        self.link.resume(rq.key);
                    }
                }
            }
        }
    }

    /// Run a request, `runs` times run before. `Some`: it missed, has said and changed nothing, and is to be run again.
    fn attempt(&mut self, rq: Req, msg: &[u8], handle: Option<u64>, runs: u32) -> Option<B::Wait> {
        self.backend.begin(runs);
        self.handle_request(rq, msg, handle);
        let missed = self.backend.end(runs);
        if missed.is_none() {
            self.close_dead_sockets();
        }
        missed
    }

    /// Close the handles of the socket nodes that went (unlinked, replaced, or removed because their owner went): a handle is closed once, by whoever took it from the backend.
    pub fn close_dead_sockets(&mut self) {
        while let Some(h) = self.backend.dead_handle() {
            self.link.close_handle(h);
        }
    }

    /// Keep a request that missed until its wait is over, and stop reading its connection. With no memory to keep it, it waits for its storage here.
    fn keep(&mut self, rq: Req, msg: &[u8], handle: Option<u64>, wait: B::Wait, runs: u32) {
        let room = self
            .parked
            .reserve(1)
            .ok()
            .and_then(|()| FVec::try_from_slice(msg).ok());
        let Some(copy) = room else {
            let _ = self.attempt(rq, msg, handle, NEVER_MISS);
            return;
        };
        let token = Token(self.next_token);
        self.next_token += 1;
        self.link.park(rq.key);
        self.backend.park(token, wait);
        let _ = self.parked.insert_reserved(
            token.0,
            Parked {
                rq,
                msg: copy,
                handle,
                runs,
            },
        );
    }

    // ---- replies ----

    fn close_ep(&mut self, ep: Option<u64>) {
        if std_take(&mut self.endpoint_ended) {
            return;
        }
        if let Some(h) = ep {
            self.link.close_handle(h);
        }
    }

    /// Hand a built reply to the transport (the connection ends if the reply cannot go). `false`: the attempt has missed and nothing was said.
    fn reply_built(&mut self, rq: Req, bytes: FVec<u8>, handle: Option<u64>) -> bool {
        // after a miss nothing is said: the request is run again
        if self.backend.before_reply() == Outcome::Suspend {
            self.close_ep(handle);
            return false;
        }
        if self.link.reply(rq, bytes, handle) == Sent::Closed {
            self.release_closed();
        }
        true
    }

    fn send(
        &mut self,
        rq: Req,
        txid: u32,
        status: i32,
        a: u64,
        payload: &[u8],
        handle: Option<u64>,
    ) {
        self.send_with(rq, txid, status, a, payload, handle, false);
    }

    /// [`Server::send`]; `use_spare`: the reply (at most [`SPARE_REPLY`] bytes) is built in the buffer kept ahead, for a request a full heap still answers.
    #[allow(clippy::too_many_arguments)]
    fn send_with(
        &mut self,
        rq: Req,
        txid: u32,
        status: i32,
        a: u64,
        payload: &[u8],
        handle: Option<u64>,
        use_spare: bool,
    ) {
        debug_assert!(!use_spare || file::REPLY_HEADER + payload.len() <= SPARE_REPLY);
        if self.backend.before_reply() == Outcome::Suspend {
            self.close_ep(handle);
            return;
        }
        let reply = file::Reply {
            txid,
            status,
            a,
            payload,
        };
        let built = if use_spare {
            self.small_reply(&reply)
        } else {
            reply.encode()
        };
        let sent = match built {
            Ok(bytes) => self.link.reply(rq, bytes, handle),
            Err(_) => self.reply_from_stack(rq, &reply, handle),
        };
        if sent == Sent::Closed {
            self.release_closed();
        }
    }

    /// The reply no buffer could be had for, built on the stack: what happened is what is said (the status, the figure, the handle), since a
    /// change that was made must not be answered as refused. A reply too long for that (a result to carry, so nothing was changed) is `NO_MEMORY`.
    fn reply_from_stack(&mut self, rq: Req, reply: &file::Reply<'_>, handle: Option<u64>) -> Sent {
        let mut out = [0u8; SPARE_REPLY];
        let (status, a, payload, handle) =
            if file::REPLY_HEADER + reply.payload.len() <= SPARE_REPLY {
                (reply.status, reply.a, reply.payload, handle)
            } else {
                self.close_ep(handle);
                (no_memory(), 0, &[][..], None)
            };
        let len = file::REPLY_HEADER + payload.len();
        out[0..4].copy_from_slice(&reply.txid.to_le_bytes());
        out[4..8].copy_from_slice(&status.to_le_bytes());
        out[8..16].copy_from_slice(&a.to_le_bytes());
        out[16..20].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        out[file::REPLY_HEADER..len].copy_from_slice(payload);
        self.link.reply_copy(rq, &out[..len], handle)
    }

    /// A reply that fits the spare buffer, built in it (no allocation if it is there); the spare is made again for the next one if the heap has room.
    fn small_reply(&mut self, reply: &file::Reply<'_>) -> Result<FVec<u8>, file::FrameError> {
        let mut out = match self.spare.take() {
            Some(v) => v,
            None => FVec::try_with_capacity(SPARE_REPLY).map_err(|_| file::FrameError::NoMemory)?,
        };
        out.clear();
        reply.encode_into(&mut out)?;
        // (the buffer just taken is on its way out; the one for the next reply is made when the heap has room, and else on the next call)
        self.spare = FVec::try_with_capacity(SPARE_REPLY).ok();
        Ok(out)
    }

    fn fail(&mut self, rq: Req, txid: u32, st: i32) {
        self.send(rq, txid, st, 0, &[], None);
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

    /// A reply buffer with its header's room made (to be filled in by `finish`).
    fn reply_buf() -> Result<FVec<u8>, i32> {
        let mut out = FVec::new();
        out.try_resize(file::REPLY_HEADER, 0).map_err(nm)?;
        Ok(out)
    }

    /// Fill in the header of a reply built after it: the payload is what follows.
    fn finish(out: &mut FVec<u8>, txid: u32, a: u64) {
        let n = (out.len() - file::REPLY_HEADER) as u32;
        out[0..4].copy_from_slice(&txid.to_le_bytes());
        out[4..8].copy_from_slice(&0i32.to_le_bytes());
        out[8..16].copy_from_slice(&a.to_le_bytes());
        out[16..20].copy_from_slice(&n.to_le_bytes());
    }

    // ---- the walk ----

    /// Does walking `comps` from `node` meet a symlink? A link in the middle always stops the walk; the last component only if `follow_last`.
    /// If so the stop is remembered for `send_status` and `true` is returned (USER-VIEW-SPEC section 5: a server never follows a link, the client does).
    fn link_on_path(
        &mut self,
        node: B::Node,
        comps: &[&[u8]],
        follow_last: bool,
    ) -> Result<bool, i32> {
        // (a step that cannot be looked at for want of memory is not a step without a link)
        let unknown = |e: i32| if e == no_memory() { Err(e) } else { Ok(false) };
        let mut at = node;
        for (i, c) in comps.iter().enumerate() {
            let id = match self.backend.lookup(at, c) {
                Ok(id) => id,
                Err(e) => return unknown(e), // missing: the ordinary error follows
            };
            match self.backend.kind(id) {
                Ok(Kind::Symlink) if i + 1 < comps.len() || follow_last => {
                    let mut t = FVec::new();
                    if let Err(e) = self.backend.read_link(id, &mut t) {
                        return unknown(e);
                    }
                    self.link_stop = Some((i + 1, t));
                    return Ok(true);
                }
                Ok(Kind::Dir) => at = id,
                Ok(_) => return Ok(false),
                Err(e) => return unknown(e),
            }
        }
        Ok(false)
    }

    // ---- the request ----

    fn handle_request(&mut self, rq: Req, msg: &[u8], endpoint: Option<u64>) {
        let key = rq.key;
        self.link_stop = None;
        let Some(c) = self.link.conn(key) else {
            self.close_ep(endpoint);
            return;
        };
        // (file times are the time of the change, not of the last open; what this request creates belongs to the connection's owner)
        self.backend.start_request(&c.ext);
        if c.role == Role::Loader {
            let (dir, ext) = (c.node, c.ext);
            return self.loader_request(rq, msg, endpoint, dir, ext);
        }
        let (is_dir, conn_rights, node, role, lid, lent) =
            (c.is_dir, c.rights, c.node, c.role, c.lid, c.lent);
        let Ok(req) = file::decode_request(msg) else {
            // (nothing was read; ending a connection is not done twice)
            let _ = self.backend.before_reply();
            self.close_ep(endpoint);
            match file::peek_txid(msg) {
                Some(t) => self.fail(rq, t, status::BAD_REQUEST),
                None => self.close_conn(key),
            }
            return;
        };
        let txid = req.txid;
        let want = op::handles(req.op);
        if want.is_none() || want != Some(usize::from(endpoint.is_some())) {
            self.close_ep(endpoint);
            return self.fail(rq, txid, status::BAD_REQUEST);
        }
        // a lock owner takes only lock operations (its rights are those it may lock with, and it is not a way to anything else)
        if role == Role::LockOwner && !op::is_lock_op(req.op) {
            self.close_ep(endpoint);
            return self.fail(rq, txid, status::BAD_REQUEST);
        }
        if role == Role::NodeOnly
            && !matches!(
                req.op,
                op::FSTAT
                    | op::SYNC
                    | op::ATTR_SET
                    | op::ATTR_GET
                    | op::ATTR_REMOVE
                    | op::ATTR_LIST
            )
        {
            self.close_ep(endpoint);
            return self.fail(rq, txid, status::BAD_REQUEST);
        }
        if req.op != op::CLONE
            && req.op != op::ACCOUNT
            && req.op != op::SYNC
            && !matches!(
                req.op,
                op::ATTR_SET | op::ATTR_GET | op::ATTR_REMOVE | op::ATTR_LIST
            )
            // (the lock operations are those of a directory too: flock and fcntl lock a directory as any open file)
            && !op::is_lock_op(req.op)
            && op::is_directory_op(req.op) != is_dir
        {
            self.close_ep(endpoint);
            let st = if is_dir {
                status::IS_DIRECTORY
            } else {
                status::NOT_DIRECTORY
            };
            return self.fail(rq, txid, st);
        }
        let need = |r: u32| conn_rights & r == r;
        let denied = Status::AccessDenied.code();
        match req.op {
            op::OPEN | op::CLONE => {
                let path: &[u8] = if req.op == op::OPEN { req.payload } else { &[] };
                if (req.op == op::OPEN && !need(pr::READ)) || req.rights & !conn_rights != 0 {
                    self.close_ep(endpoint);
                    return self.fail(rq, txid, denied);
                }
                let Some(account) = self.link.account_of(key) else {
                    self.close_ep(endpoint);
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                let opened = self.open(
                    key,
                    account,
                    node,
                    conn_rights,
                    path,
                    // (an `OPEN_NODE` of a socket node is the one open of it that is not refused: SKT6, for chmod; the bit is internal, above the wire's flags)
                    if req.op == op::OPEN && req.b & file::OPEN_NODE != 0 {
                        req.flags | NODE_ONLY
                    } else {
                        req.flags
                    },
                    req.rights,
                    false,
                    None,
                    endpoint,
                );
                match opened {
                    Ok((kind, stream)) => self.send(rq, txid, 0, u64::from(kind), &[], stream),
                    Err(s) => {
                        // (the endpoint of a request that will be run again stays)
                        if !self.backend.missed() {
                            self.close_ep(endpoint);
                        }
                        self.send_status(rq, txid, s);
                    }
                }
            }
            op::ACCOUNT => {
                // A clone that is the root of a new account (R-SPEC.md section 3): `a` is the connection limit (low 32 bits) and the in-flight
                // limit (high 32), `b` the bytes held for slow readers. The rights field names the new root's rights, which may not exceed this
                // connection's (refused as a `Clone` is; OD194). They are the connection's nominal rights (the open skips the node's own
                // restrictions, which the data layer enforces whatever a connection says: a root with every right on a read-only node writes nothing there).
                let rights = match account_rights(req.flags, req.rights, conn_rights) {
                    Ok(r) => r,
                    Err(st) => {
                        self.close_ep(endpoint);
                        return self.fail(rq, txid, st);
                    }
                };
                let Ok(held_bytes) = u32::try_from(req.b) else {
                    self.close_ep(endpoint);
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                // `c`, the file bytes (OD197): the payload, empty for none of its own
                let Some(file_bytes) =
                    file::account_file_bytes(req.payload).and_then(Limits::file_bytes_from_wire)
                else {
                    self.close_ep(endpoint);
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                let limits = Limits {
                    conns: req.a as u32,
                    held_bytes,
                    inflight: (req.a >> 32) as u32,
                    stream_bytes: u64::MAX,
                    file_bytes,
                };
                let Some(parent) = self.link.account_of(key) else {
                    self.close_ep(endpoint);
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                let mut opened = self.link.open_account(parent, limits);
                // (exec Files that have gone may still be charged: they do not refuse an account)
                if matches!(opened, Err(Refuse::Quota)) && !self.exec_charges.is_empty() {
                    self.sweep_exec();
                    opened = self.link.open_account(parent, limits);
                }
                let account = match opened {
                    Ok(a) => a,
                    Err(Refuse::Quota) => {
                        self.close_ep(endpoint);
                        return self.fail(rq, txid, status::QUOTA);
                    }
                    Err(Refuse::NoMemory) => {
                        self.close_ep(endpoint);
                        return self.fail(rq, txid, no_memory());
                    }
                    Err(_) => {
                        // looser than the connection's own account allows
                        self.close_ep(endpoint);
                        return self.fail(rq, txid, status::BAD_REQUEST);
                    }
                };
                let opened = self.open(
                    key,
                    account,
                    node,
                    conn_rights,
                    &[],
                    0,
                    rights,
                    true,
                    Some(file_bytes),
                    endpoint,
                );
                match opened {
                    // (the root of an account is a directory: it carries no stream)
                    Ok((kind, stream)) => self.send(rq, txid, 0, u64::from(kind), &[], stream),
                    Err(s) => {
                        self.link.close_account(account);
                        if !self.backend.missed() {
                            self.close_ep(endpoint);
                        }
                        self.send_status(rq, txid, s);
                    }
                }
            }
            op::READDIR => {
                if !need(pr::ENUMERATE) {
                    return self.fail(rq, txid, denied);
                }
                let cookie = if req.payload.is_empty() {
                    None
                } else if file::valid_name(req.payload).is_ok() {
                    Some(req.payload)
                } else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                self.read_dir(rq, txid, node, cookie, req.b);
            }
            op::MKDIR | op::UNLINK => {
                self.backend.changed(node);
                if !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                let r = if req.op == op::MKDIR {
                    self.backend.mkdir(node, req.payload)
                } else {
                    self.backend.unlink(node, req.payload)
                };
                self.send(rq, txid, r.err().unwrap_or(0), 0, &[], None);
            }
            op::RENAME => {
                self.backend.changed(node);
                if !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                // `a` bytes of old path, then the new path (the payload holds nothing else)
                let split = usize::try_from(req.a)
                    .ok()
                    .filter(|n| *n <= req.payload.len());
                let Some(n) = split else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                let (old, new) = req.payload.split_at(n);
                let (old, new) = match (components(old), components(new)) {
                    (Ok(o), Ok(n)) => (o, n),
                    (Err(e), _) | (_, Err(e)) => return self.fail(rq, txid, e),
                };
                let r = self.rename(node, &old, &new, req.flags & flags::EXCLUSIVE != 0);
                self.send(rq, txid, r.err().unwrap_or(0), 0, &[], None);
            }
            op::STAT => {
                if !need(pr::READ) {
                    return self.fail(rq, txid, denied);
                }
                let target = if req.payload.is_empty() {
                    Ok(node)
                } else {
                    let walked = with_components(req.payload, |comps| match comps {
                        Ok(comps) => {
                            match self.link_on_path(node, comps, req.flags & flags::NOFOLLOW == 0) {
                                Ok(true) => Err(status::SYMLINK),
                                Ok(false) => Ok(self.backend.walk(node, comps)),
                                Err(e) => Err(e),
                            }
                        }
                        Err(e) => Err(e),
                    });
                    match walked {
                        Ok(t) => t,
                        Err(status::SYMLINK) => return self.send_status(rq, txid, status::SYMLINK),
                        Err(e) => return self.fail(rq, txid, e),
                    }
                };
                self.stat_reply(rq, txid, target);
            }
            op::FSTAT => {
                // (a descriptor opened for writing may describe itself, as POSIX `fstat` allows: `tar` does it on its archive)
                if !need(pr::READ) && !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                self.stat_reply(rq, txid, Ok(node));
            }
            op::GETSIZE => {
                // (a writer may learn the size too: `lseek(SEEK_END)` and append need it)
                if !need(pr::READ) && !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                match self.backend.size(node) {
                    Ok(n) => self.send(rq, txid, 0, n, &[], None),
                    Err(e) => self.fail(rq, txid, e),
                }
            }
            op::SETSIZE => {
                self.backend.changed(node);
                if !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                // (OD426: a file that runs is not cut or grown)
                if self.backend.exec_files(node) > 0 {
                    return self.fail(rq, txid, status::TEXT_BUSY);
                }
                let r = self.backend.set_size(node, req.a);
                self.send(rq, txid, r.err().unwrap_or(0), 0, &[], None);
            }
            op::READ => {
                if !need(pr::READ) {
                    return self.fail(rq, txid, denied);
                }
                if req.b as usize > file::MAX_IO {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                }
                if self.backend.by_stream(node) {
                    return self.fail(rq, txid, Status::NotSupported.code());
                }
                self.read(rq, txid, key, node, req.a, req.b as usize);
            }
            op::WRITE => {
                self.backend.changed(node);
                if !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                if self.backend.by_stream(node) {
                    return self.fail(rq, txid, Status::NotSupported.code());
                }
                match self.backend.write(node, req.a, req.payload) {
                    Ok(n) => self.send(rq, txid, 0, n as u64, &[], None),
                    Err(e) => self.fail(rq, txid, e),
                }
            }
            op::LOCK_OWNER
            | op::LOCK
            | op::LOCK_WAIT
            | op::UNLOCK
            | op::TESTLOCK
            | op::LOCK_CANCEL
            | op::LOCK_RIGHTS => self.lock_op(rq, &req, endpoint, (node, conn_rights, role, lid)),
            op::ATTR_SET => {
                if !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                let Ok((ty, name, value)) = file::decode_attr_set(req.payload) else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                let r = self.backend.attr_set(node, ty, name, value);
                self.send(rq, txid, r.err().unwrap_or(0), 0, &[], None);
            }
            op::ATTR_GET => {
                if !need(pr::READ) {
                    return self.fail(rq, txid, denied);
                }
                let mut v = FVec::new();
                match self.backend.attr_get(node, req.payload, &mut v) {
                    Ok(ty) => self.send(rq, txid, 0, u64::from(ty), &v, None),
                    Err(e) => self.fail(rq, txid, e),
                }
            }
            op::ATTR_REMOVE => {
                if !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                self.backend.changed(node);
                let r = self.backend.attr_remove(node, req.payload);
                self.send(rq, txid, r.err().unwrap_or(0), 0, &[], None);
            }
            op::ATTR_LIST => {
                if !need(pr::READ) {
                    return self.fail(rq, txid, denied);
                }
                self.attr_list(rq, txid, node, req.payload);
            }
            op::MAKE_INDEX => {
                // (the INDEX right is not defined yet, T109(3): writing is what the server asks for)
                if !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                let Ok((ty, name)) = file::decode_make_index(req.payload) else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                let r = self.backend.make_index(ty, name);
                self.send(rq, txid, r.err().unwrap_or(0), 0, &[], None);
            }
            op::QUERY => {
                if !need(pr::ENUMERATE) {
                    return self.fail(rq, txid, denied);
                }
                let Ok(q) = file::decode_query(req.a, req.b, req.payload) else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                self.query(rq, txid, node, &q);
            }
            op::GETVMO => {
                if !need(pr::READ) {
                    return self.fail(rq, txid, denied);
                }
                if req.flags & !file::getvmo::EXEC != 0 {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                }
                // (without EXECUTE the exec form answers as the plain one does)
                let exec = req.flags & file::getvmo::EXEC != 0 && need(pr::EXECUTE);
                // (OD426: a file open for writing is not run; the File this makes is counted from its making, so no writer gets between)
                if exec && self.backend.writers(node) > 0 {
                    return self.fail(rq, txid, status::TEXT_BUSY);
                }
                self.get_vmo(rq, txid, (node, conn_rights, lent), exec);
            }
            op::SYNC => {
                let r = self.backend.sync(node);
                self.send(rq, txid, r.err().unwrap_or(0), 0, &[], None);
            }
            op::MAKE_ROOM => {
                // (a connection with WRITE; `why` is one of the two the protocol defines)
                if !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                if req.flags != file::room::BUDGET && req.flags != file::room::QUOTA {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                }
                match self
                    .backend
                    .make_room(node, rq, txid, req.a, req.b, req.flags)
                {
                    Ok(Room::Now(a)) => self.room_done(rq, txid, Ok(a)),
                    Ok(Room::Later) => {}
                    Err(st) => self.fail(rq, txid, st),
                }
            }
            op::MKSOCK => {
                if !need(pr::CREATE) {
                    self.close_ep(endpoint);
                    return self.fail(rq, txid, denied);
                }
                // (`b` says the type and the flags: a type or a flag that is not defined is a bad request, and the name is one component, as `MKDIR`'s)
                let (Some((ty, fl)), Ok(mode), Some(ep)) = (
                    file::sock::decode_operand(req.b),
                    u32::try_from(req.a),
                    endpoint,
                ) else {
                    self.close_ep(endpoint);
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                if mode & !0o7777 != 0 {
                    self.close_ep(endpoint);
                    return self.fail(rq, txid, status::BAD_REQUEST);
                }
                self.backend.changed(node);
                let r = self.backend.mksock(
                    node,
                    req.payload,
                    mode,
                    ty,
                    fl & file::sock::WITH_OWNER != 0,
                    ep,
                );
                // (the handle is the backend's once it is made; a refusal leaves it the handler's, and an attempt that will be run again keeps it for the rerun)
                if r.is_err() && !self.backend.missed() {
                    self.close_ep(endpoint);
                }
                self.send(rq, txid, r.err().unwrap_or(0), 0, &[], None);
            }
            op::CONNSOCK => {
                if !need(pr::WRITE) {
                    return self.fail(rq, txid, denied);
                }
                let target = with_components(req.payload, |comps| match comps {
                    Ok(comps) => match self.link_on_path(node, comps, true) {
                        Ok(true) => Err(status::SYMLINK),
                        Ok(false) => self.backend.walk(node, comps),
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                });
                let reached = match target {
                    Ok(t) => self.backend.connsock(t),
                    Err(e) => Err(e),
                };
                match reached {
                    Ok((ty, h)) => self.send(rq, txid, 0, u64::from(ty), &[], Some(h)),
                    Err(status::SYMLINK) => self.send_status(rq, txid, status::SYMLINK),
                    Err(e) => self.fail(rq, txid, e),
                }
            }
            op::SYMLINK => {
                if !need(pr::CREATE) {
                    return self.fail(rq, txid, denied);
                }
                // `a` bytes of path, then the target
                let split = usize::try_from(req.a)
                    .ok()
                    .filter(|n| *n <= req.payload.len());
                let Some(n) = split else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                let (path, target) = req.payload.split_at(n);
                let comps = match components(path) {
                    Ok(c) => c,
                    Err(e) => return self.fail(rq, txid, e),
                };
                let Ok((last, parents)) = split_last(&comps) else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                match self.link_on_path(node, parents, true) {
                    Ok(true) => return self.send_status(rq, txid, status::SYMLINK),
                    Ok(false) => {}
                    Err(e) => return self.fail(rq, txid, e),
                }
                let r = match self.backend.walk(node, parents) {
                    Ok(parent) => self.backend.symlink(node, parent, last, target),
                    Err(e) => Err(e),
                };
                self.backend.changed(node);
                self.send(rq, txid, r.err().unwrap_or(0), 0, &[], None);
            }
            op::READLINK => {
                if !need(pr::READ) {
                    return self.fail(rq, txid, denied);
                }
                let comps = match components(req.payload) {
                    Ok(c) => c,
                    Err(e) => return self.fail(rq, txid, e),
                };
                // (the link itself is the last component: only links in the middle stop the walk)
                match self.link_on_path(node, &comps, false) {
                    Ok(true) => return self.send_status(rq, txid, status::SYMLINK),
                    Ok(false) => {}
                    Err(e) => return self.fail(rq, txid, e),
                }
                let mut t = FVec::new();
                let r = match self.backend.walk(node, &comps) {
                    Ok(id) => self.backend.read_link(id, &mut t),
                    Err(e) => Err(e),
                };
                match r {
                    Ok(()) => self.send(rq, txid, 0, t.len() as u64, &t, None),
                    Err(e) => self.fail(rq, txid, e),
                }
            }
            _ => {
                self.close_ep(endpoint);
                self.fail(rq, txid, status::BAD_REQUEST);
            }
        }
    }

    /// `GETVMO`, the connection's rights checked. An exec form that makes a File of its own is charged before the File is made, and the charge goes back if none is.
    fn get_vmo(
        &mut self,
        rq: Req,
        txid: u32,
        (node, conn_rights, lent): (B::Node, u32, Lent),
        exec: bool,
    ) {
        let mut charged = None;
        if exec && self.backend.exec_makes_file(node) {
            let Some(account) = self.link.account_of(rq.key) else {
                return self.fail(rq, txid, status::BAD_REQUEST);
            };
            if let Err(st) = self.charge_exec(node, account) {
                return self.fail(rq, txid, st);
            }
            charged = Some(account);
        }
        let made = self.backend.get_vmo(node, conn_rights, lent, exec);
        // (an attempt that missed is run again: it keeps neither the File nor the charge)
        let missed = self.backend.before_reply() == Outcome::Suspend;
        if let Some(account) = charged {
            if missed || made.is_err() {
                self.uncharge_exec(node, account);
            }
        }
        match made {
            Ok((h, _)) if missed => self.link.close_handle(h),
            Ok((h, len)) => self.send(rq, txid, 0, 0, &len.to_le_bytes(), Some(h)),
            Err(st) => self.fail(rq, txid, st),
        }
    }

    /// One more exec File of `node` is charged to `account`. The node's charges are first brought down to the Files that can be left, so
    /// that what a file is charged, all accounts together, is never more than one over the Files of it that are held. A refusal sweeps
    /// every node and tries once more.
    fn charge_exec(&mut self, node: B::Node, account: AccountId) -> Result<(), i32> {
        self.sweep_let_go();
        self.trim_exec(node);
        self.exec_charges.retain(|c| c.files != 0);
        self.exec_charges.try_reserve(1).map_err(nm)?;
        let mut charge = self.link.charge_held(account, EXEC_FILE_COST);
        if matches!(charge, Err(Refuse::Quota)) {
            self.sweep_exec();
            charge = self.link.charge_held(account, EXEC_FILE_COST);
        }
        match charge {
            Ok(()) => {}
            Err(Refuse::Quota) => return Err(status::QUOTA),
            Err(_) => return Err(no_memory()),
        }
        match self
            .exec_charges
            .iter_mut()
            .find(|c| c.node == node && c.account == account)
        {
            Some(c) => c.files += 1,
            // (the room was made above, and a sweep only removes)
            None => self
                .exec_charges
                .try_push(ExecCharge {
                    node,
                    account,
                    files: 1,
                })
                .map_err(nm)?,
        }
        Ok(())
    }

    fn uncharge_exec(&mut self, node: B::Node, account: AccountId) {
        if let Some(c) = self
            .exec_charges
            .iter_mut()
            .find(|c| c.node == node && c.account == account)
        {
            c.files -= 1;
            self.link.release_held(account, EXEC_FILE_COST);
        }
        self.exec_charges.retain(|c| c.files != 0);
    }

    /// Bring the charges of `node`'s exec Files down to the kernel's count of those that can be left, the latest account charged for the node first. The kernel counts
    /// per file, not per account: while one account holds a File, the charge of it may stand at another that has let its own go (so an account may
    /// pass its limit by what others are still charged for; all together are charged for every File held). The entries that reach 0 stay for the
    /// caller to drop.
    fn trim_exec(&mut self, node: B::Node) {
        let total: u32 = self
            .exec_charges
            .iter()
            .filter(|c| c.node == node)
            .map(|c| c.files)
            .sum();
        if total == 0 {
            return;
        }
        let mut gone = total.saturating_sub(self.backend.exec_files(node));
        for i in (0..self.exec_charges.len()).rev() {
            let c = &mut self.exec_charges[i];
            if c.node == node && gone != 0 {
                let n = c.files.min(gone);
                c.files -= n;
                gone -= n;
                let account = c.account;
                self.link.release_held(account, n * EXEC_FILE_COST);
            }
        }
    }

    /// [`Server::trim_exec`] for every node: before a refusal for `held_bytes`.
    fn sweep_exec(&mut self) {
        for i in 0..self.exec_charges.len() {
            let node = self.exec_charges[i].node;
            if !self.exec_charges[..i].iter().any(|c| c.node == node) {
                self.trim_exec(node);
            }
        }
        self.exec_charges.retain(|c| c.files != 0);
    }

    /// Return the charges of the exec Files of the nodes the backend has let go: the server's loop calls this after what can end a file's last holder.
    pub fn sweep_let_go(&mut self) {
        while let Some(node) = self.backend.take_let_go() {
            for i in 0..self.exec_charges.len() {
                let c = &mut self.exec_charges[i];
                if c.node == node {
                    let (account, n) = (c.account, c.files);
                    c.files = 0;
                    self.link.release_held(account, n * EXEC_FILE_COST);
                }
            }
            self.exec_charges.retain(|c| c.files != 0);
        }
    }

    /// The lock operations (STR13). Every one answers at once. `(node, conn_rights, role, lid)` are the connection's.
    fn lock_op(
        &mut self,
        rq: Req,
        req: &file::Request<'_>,
        endpoint: Option<u64>,
        (node, conn_rights, role, lid): (B::Node, u32, Role, u64),
    ) {
        let txid = req.txid;
        // (nothing here touches storage, so an attempt never misses in this arm; one that has missed is run again, with its endpoint)
        if self.backend.before_reply() == Outcome::Suspend {
            return;
        }
        let refuse = |this: &mut Self, st: i32| {
            this.close_ep(endpoint);
            this.fail(rq, txid, st);
        };
        if role == Role::Node && conn_rights & (pr::READ | pr::WRITE) == 0 {
            return refuse(self, Status::AccessDenied.code());
        }
        match req.op {
            op::LOCK_OWNER => {
                if role == Role::LockOwner {
                    return refuse(self, status::BAD_REQUEST);
                }
                let Some(ep) = endpoint else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                let (Some(c), Some(account)) =
                    (self.link.conn(rq.key), self.link.account_of(rq.key))
                else {
                    return refuse(self, status::BAD_REQUEST);
                };
                let parent_ext = c.ext;
                // (the connection limit comes first, as for an open: a refused owner has made nothing)
                match self.link.admit(account) {
                    Ok(()) => {}
                    Err(Refuse::NoMemory) => return refuse(self, no_memory()),
                    Err(_) => return refuse(self, status::QUOTA),
                }
                let ext = match self.backend.child_ext(&parent_ext, None) {
                    Ok(e) => e,
                    Err(st) => return refuse(self, st),
                };
                let koid = self.link.koids(ep).0;
                if koid == 0 {
                    self.backend.drop_ext(ext);
                    return refuse(self, status::BAD_REQUEST);
                }
                // (one channel end sent twice has one koid: the second owner is refused, so that no owner's entry is another's)
                if self.owner_keys.contains_key(&koid) {
                    self.backend.drop_ext(ext);
                    return refuse(self, status::BAD_REQUEST);
                }
                if self.owner_keys.reserve(1).is_err() {
                    self.backend.drop_ext(ext);
                    return refuse(self, no_memory());
                }
                // (the owner keeps the file connection's right to read and to write: what it may lock)
                match self.try_conn(
                    account,
                    ep,
                    node,
                    conn_rights & (pr::READ | pr::WRITE),
                    false,
                    ext,
                ) {
                    Ok(key) => {
                        let Some(c) = self.link.conn_mut(key) else {
                            return self.fail(rq, txid, status::BAD_REQUEST);
                        };
                        c.role = Role::LockOwner;
                        c.koid = koid;
                        let owner = c.lid;
                        // (the room was reserved above)
                        let _ = self.owner_keys.insert_reserved(koid, key);
                        let id = self.backend.node_id(node);
                        if self.plocks.open_owner(owner, id, req.a, req.b).is_err() {
                            // (the connection owns the endpoint now: ending it closes it)
                            self.close_conn(key);
                            return self.fail(rq, txid, no_memory());
                        }
                        self.send(rq, txid, 0, 0, &[], None);
                    }
                    Err(st) => {
                        self.backend.drop_ext(ext);
                        refuse(self, st);
                    }
                }
            }
            op::LOCK_RIGHTS => {
                // (the endpoint is the peer of an owner's channel: held by the owner's holders only)
                let Some(ep) = endpoint else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                if role != Role::Node {
                    return refuse(self, status::BAD_REQUEST);
                }
                let peer = self.link.koids(ep).1;
                let key = self.owner_keys.get(&peer).copied();
                self.close_ep(endpoint);
                let Some(c) = key.and_then(|k| self.link.conn_mut(k)) else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                if c.role != Role::LockOwner || c.node != node {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                }
                c.rights |= conn_rights & (pr::READ | pr::WRITE);
                self.send(rq, txid, 0, 0, &[], None);
            }
            op::LOCK | op::LOCK_WAIT => {
                let (Some(kind), Some(r)) = (lock_kind(req.payload), lock_range(req.a, req.b))
                else {
                    return refuse(self, status::BAD_REQUEST);
                };
                // (a range lock is of what the owner may do with the file: a shared one needs the right to read, an exclusive one the right to write)
                if role == Role::LockOwner {
                    let need = if kind == LockKind::Exclusive {
                        pr::WRITE
                    } else {
                        pr::READ
                    };
                    if conn_rights & need == 0 {
                        return refuse(self, Status::AccessDenied.code());
                    }
                }
                // a whole-file lock is of the whole file
                if role == Role::Node && (r.start != 0 || r.end != lock::END) {
                    return refuse(self, status::BAD_REQUEST);
                }
                // (a request that waits carries the endpoint the grant is told on: one that does not queue closes it)
                let wait = if req.op == op::LOCK_WAIT {
                    endpoint
                } else {
                    None
                };
                if role == Role::Node {
                    if !self.flocks.has_owner(lid) {
                        let id = self.backend.node_id(node);
                        if self.flocks.open_owner(lid, id, 0, 0).is_err() {
                            return refuse(self, no_memory());
                        }
                    }
                    // Converting a whole-file lock: one that nobody holds up is made at once, in place (a refusal for want of room then changes nothing). One that
                    // is held up is not atomic (flock(2)): the old lock is let go first, and the request then waits, or fails, without it. A request for the kind
                    // already held changes nothing.
                    match self.flocks.held_kind(lid) {
                        Some(k) if k == kind => {
                            self.close_ep(endpoint);
                            return self.send(rq, txid, 0, 0, &[], None);
                        }
                        Some(_) => {
                            match self.flocks.request(
                                lid,
                                kind,
                                r,
                                None,
                                &mut LinkSink::of(&mut self.link),
                            ) {
                                Ok(LockReply::Granted) => {
                                    self.close_ep(endpoint);
                                    return self.send(rq, txid, 0, 0, &[], None);
                                }
                                Err(Refused::NoMemory) => return refuse(self, no_memory()),
                                Err(Refused::Limit) => return refuse(self, status::LOCK_LIMIT),
                                _ => {}
                            }
                            let _ = self
                                .flocks
                                .unlock(lid, r, &mut LinkSink::of(&mut self.link));
                        }
                        None => {}
                    }
                }
                let table = if role == Role::LockOwner {
                    &mut self.plocks
                } else {
                    &mut self.flocks
                };
                match table.request(lid, kind, r, wait, &mut LinkSink::of(&mut self.link)) {
                    Ok(LockReply::Granted) => {
                        self.close_ep(endpoint);
                        self.send(rq, txid, 0, 0, &[], None);
                    }
                    // (the table keeps the endpoint)
                    Ok(LockReply::Queued(t)) => self.send(rq, txid, 0, t, &[], None),
                    Ok(LockReply::Busy) => refuse(self, status::LOCK_BUSY),
                    Ok(LockReply::Deadlock) => refuse(self, status::DEADLOCK),
                    Err(Refused::NoMemory) => refuse(self, no_memory()),
                    Err(Refused::Limit) => refuse(self, status::LOCK_LIMIT),
                    Err(Refused::NoOwner) => refuse(self, status::BAD_REQUEST),
                }
            }
            op::UNLOCK => {
                let r = if role == Role::Node {
                    Range {
                        start: 0,
                        end: lock::END,
                    }
                } else {
                    let Some(r) = lock_range(req.a, req.b) else {
                        return self.fail(rq, txid, status::BAD_REQUEST);
                    };
                    r
                };
                let table = if role == Role::LockOwner {
                    &mut self.plocks
                } else {
                    &mut self.flocks
                };
                match table.unlock(lid, r, &mut LinkSink::of(&mut self.link)) {
                    // (a connection that never locked holds nothing)
                    Ok(()) | Err(Refused::NoOwner) => self.send(rq, txid, 0, 0, &[], None),
                    Err(Refused::NoMemory) => self.fail(rq, txid, no_memory()),
                    Err(Refused::Limit) => self.fail(rq, txid, status::LOCK_LIMIT),
                }
            }
            op::TESTLOCK => {
                let (Some(kind), Some(r)) = (lock_kind(req.payload), lock_range(req.a, req.b))
                else {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                };
                if role != Role::LockOwner {
                    return self.fail(rq, txid, status::BAD_REQUEST);
                }
                match self.plocks.test(lid, kind, r) {
                    None => self.send(rq, txid, 0, 0, &[], None),
                    Some(c) => {
                        let wire = lock::Conflict {
                            start: c.range.start,
                            end: c.range.end,
                            kind: match c.kind {
                                LockKind::Shared => lock::SHARED,
                                LockKind::Exclusive => lock::EXCLUSIVE,
                            },
                            pid: c.pid,
                        };
                        self.send(rq, txid, 0, wire.start, &wire.to_bytes(), None);
                    }
                }
            }
            _ => {
                // LOCK_CANCEL: the ticket of a request this connection made
                let table = if role == Role::LockOwner {
                    &mut self.plocks
                } else {
                    &mut self.flocks
                };
                let was = table.cancel(lid, req.a, &mut LinkSink::of(&mut self.link));
                self.send(rq, txid, 0, u64::from(was), &[], None);
            }
        }
    }

    fn rename(
        &mut self,
        node: B::Node,
        old: &[&[u8]],
        new: &[&[u8]],
        exclusive: bool,
    ) -> Result<(), i32> {
        let (old_last, old_parents) = split_last(old)?;
        let (new_last, new_parents) = split_last(new)?;
        let from = self.backend.walk(node, old_parents)?;
        let to = self.backend.walk(node, new_parents)?;
        self.backend
            .rename(node, from, old_last, to, new_last, exclusive)
    }

    fn stat_reply(&mut self, rq: Req, txid: u32, target: Result<B::Node, i32>) {
        // (a `STAT` keeps nothing: it is answered from the spare reply buffer, so a server with a full heap still answers it, OOM1)
        match target.and_then(|id| self.backend.stat(id)) {
            Ok(s) => self.send_with(rq, txid, 0, s.size, &s.to_bytes(), None, true),
            Err(e) => self.send_with(rq, txid, e, 0, &[], None, true),
        }
    }

    /// `READ`: the reply is built where it is, header first.
    fn read(&mut self, rq: Req, txid: u32, key: u64, node: B::Node, offset: u64, len: usize) {
        let mut out = match Self::reply_buf() {
            Ok(o) => o,
            Err(e) => return self.fail(rq, txid, e),
        };
        let Some(c) = self.link.conn_mut(key) else {
            return;
        };
        if let Err(e) = self.backend.read(&mut c.ext, node, offset, len, &mut out) {
            return self.fail(rq, txid, e);
        }
        let n = (out.len() - file::REPLY_HEADER) as u64;
        Self::finish(&mut out, txid, n);
        if self.reply_built(rq, out, None) {
            if let Some(c) = self.link.conn_mut(key) {
                self.backend.after_read(&mut c.ext, node, offset, n);
            }
        }
    }

    /// `READDIR`: the entries go into the reply as they come, as many as `b` (the page's bytes) allows, and the listing's one buffer is the reply.
    fn read_dir(&mut self, rq: Req, txid: u32, node: B::Node, cookie: Option<&[u8]>, b: u64) {
        // (a page is at most this many entries: what is gathered at once)
        const PAGE_ENTRIES: usize = 128;
        let max = file::REPLY_HEADER + file::dir_page(b);
        let mut out = match Self::reply_buf() {
            Ok(o) => o,
            Err(e) => return self.fail(rq, txid, e),
        };
        let (mut count, mut refused) = (0u64, false);
        let listed = self
            .backend
            .read_dir(
                node,
                cookie,
                PAGE_ENTRIES,
                &mut |name, k, id| match file::push_entry_kind(
                    &mut out,
                    max,
                    kind_byte(k),
                    id,
                    name,
                ) {
                    Ok(true) => {
                        count += 1;
                        true
                    }
                    Ok(false) => false,
                    Err(_) => {
                        refused = true;
                        false
                    }
                },
            );
        match listed {
            Ok(()) if refused => self.fail(rq, txid, no_memory()),
            Ok(()) => {
                Self::finish(&mut out, txid, count);
                self.reply_built(rq, out, None);
            }
            Err(e) => self.fail(rq, txid, e),
        }
    }

    /// `ATTR_LIST`: the names after the cookie that fit one reply; `a` says whether more remain.
    fn attr_list(&mut self, rq: Req, txid: u32, node: B::Node, after: &[u8]) {
        let mut out = match Self::reply_buf() {
            Ok(o) => o,
            Err(e) => return self.fail(rq, txid, e),
        };
        let (mut more, mut refused) = (false, false);
        let listed = self.backend.attr_list(node, after, &mut |name| {
            if out.len() - file::REPLY_HEADER + 2 + name.len() > file::MAX_IO {
                more = true;
                return false;
            }
            let put = out
                .try_extend_from_slice(&(name.len() as u16).to_le_bytes())
                .and_then(|()| out.try_extend_from_slice(name));
            if put.is_err() {
                refused = true;
                return false;
            }
            true
        });
        match listed {
            Ok(()) if refused => self.fail(rq, txid, no_memory()),
            Ok(()) => {
                Self::finish(&mut out, txid, u64::from(more));
                self.reply_built(rq, out, None);
            }
            Err(e) => self.fail(rq, txid, e),
        }
    }

    /// `QUERY`: the backend searches and fills the reply as it goes.
    fn query(&mut self, rq: Req, txid: u32, node: B::Node, q: &file::Query<'_>) {
        let out = match Self::reply_buf() {
            Ok(o) => o,
            Err(e) => return self.fail(rq, txid, e),
        };
        let mut reply = QueryReply::new(out);
        match self.backend.query(node, q, &mut reply) {
            Ok(()) => match reply.a {
                Some(a) => {
                    let mut out = reply.out;
                    Self::finish(&mut out, txid, a);
                    self.reply_built(rq, out, None);
                }
                None => self.fail(rq, txid, status::BAD_REQUEST),
            },
            Err(e) => self.fail(rq, txid, e),
        }
    }

    /// Open (or clone, with an empty `path`) a node and bind `endpoint` to it. Returns the kind byte (1 file, 2 directory, 3 symlink) and the handle the client makes its
    /// stream from, if the backend gave one (STR17), or a status.
    /// `account_file_bytes` is `Some` for an `ACCOUNT` request.
    #[allow(clippy::too_many_arguments)]
    fn open(
        &mut self,
        key: u64,
        account: AccountId,
        dir: B::Node,
        dir_rights: u32,
        path: &[u8],
        fl: u16,
        want: u32,
        same_rights: bool,
        account_file_bytes: Option<u32>,
        endpoint: Option<u64>,
    ) -> Result<(u8, Option<u64>), i32> {
        let Some(endpoint) = endpoint else {
            return Err(status::BAD_REQUEST);
        };
        self.backend.changed(dir);
        // (what the new connection keeps for the backend: made first, and given back on every refusal)
        let Some(parent) = self.link.conn(key) else {
            return Err(status::BAD_REQUEST);
        };
        let ext = self.backend.child_ext(&parent.ext, account_file_bytes)?;
        // (the root of a new account is not a way to a file's data: its reply carries no stream)
        let with_stream = account_file_bytes.is_none();
        match self.open_node(
            account,
            dir,
            dir_rights,
            path,
            fl,
            want,
            (same_rights, with_stream),
            ext,
            endpoint,
        ) {
            Ok(opened) => Ok(opened),
            Err(OpenErr::Before(st)) => {
                self.backend.drop_ext(ext);
                Err(st)
            }
            // (a connection that was made and then ended gave its state back with it)
            Err(OpenErr::After(st)) => {
                // (after a miss the request is run again, and the endpoint is the connection's no more: the rerun finds it closed with the connection, as before)
                self.endpoint_ended = !self.backend.missed();
                Err(st)
            }
        }
    }

    /// The part of an open that follows the state's making: the checks, the node, the connection, the truncate.
    #[allow(clippy::too_many_arguments)]
    fn open_node(
        &mut self,
        account: AccountId,
        dir: B::Node,
        dir_rights: u32,
        path: &[u8],
        fl: u16,
        want: u32,
        (same_rights, with_stream): (bool, bool),
        ext: B::Ext,
        endpoint: u64,
    ) -> Result<(u8, Option<u64>), OpenErr> {
        let denied = Status::AccessDenied.code();
        // An open of the node itself (`chmod`, `chown`) is not given the file's data: it is no writer (OD426).
        let data = with_stream && fl & NODE_ONLY == 0;
        // The connection limit comes first: nothing may be created or truncated for an open that is going to be refused.
        match self.link.admit(account) {
            Ok(()) => {}
            Err(Refuse::NoMemory) => return Err(OpenErr::Before(no_memory())),
            Err(_) => return Err(OpenErr::Before(status::QUOTA)),
        }
        // A clone (or an open of an empty path) names the node it is on: no flag applies.
        let fl = if path.is_empty() { 0 } else { fl };
        // (`made`: the directory and name of a node this open created, for `undo`, which must not need memory to find it again)
        let (target, made) = if path.is_empty() {
            (dir, None)
        } else {
            let comps = components(path)?;
            let (last, parents) = split_last(&comps)?;
            let follow = fl & flags::NOFOLLOW == 0 && fl & flags::EXCLUSIVE == 0;
            if self.link_on_path(dir, &comps, follow)? {
                return Err(status::SYMLINK.into());
            }
            let parent = self.backend.walk(dir, parents)?;
            match self.backend.lookup(parent, last) {
                Ok(id) => {
                    if fl & flags::CREATE != 0 && fl & flags::EXCLUSIVE != 0 {
                        return Err(status::EXISTS.into());
                    }
                    (id, None)
                }
                Err(st) if st == status::NOT_FOUND && fl & flags::CREATE != 0 => {
                    if dir_rights & pr::CREATE == 0 {
                        return Err(denied.into());
                    }
                    (
                        self.backend.create_file(parent, last)?,
                        Some((parent, *last)),
                    )
                }
                Err(e) => return Err(e.into()),
            }
        };
        let made = made.map(|(dir, name)| (dir, name, target));
        let kind = match self.backend.kind(target) {
            Ok(k) => k,
            Err(e) => return Err(self.undo(made, e)),
        };
        let is_dir = kind == Kind::Dir;
        // a socket is reached with CONNSOCK (an open of one is refused: the node a create made is not this: it is a file)
        if kind == Kind::Socket && fl & NODE_ONLY == 0 {
            return Err(status::IS_SOCKET.into());
        }
        if kind == Kind::Socket
            && (want & (pr::READ | pr::WRITE) != want
                || fl & (flags::TRUNCATE | flags::APPEND | flags::DIRECTORY) != 0)
        {
            return Err(self.undo(made, status::BAD_REQUEST));
        }
        if fl & flags::DIRECTORY != 0 && !is_dir {
            return Err(self.undo(made, status::NOT_DIRECTORY));
        }
        if is_dir && fl & flags::DIRECTORY == 0 && !path.is_empty() {
            return Err(self.undo(made, status::IS_DIRECTORY));
        }
        // Asking to write something read-only is refused (rights only shrink, and a read-only node never grants WRITE or CREATE).
        // A clone of a directory connection (an empty path) asks the node nothing: it is the same node with equal or fewer rights
        // (S4-SPEC section 4), and the rights of the connection it comes from may be an account root's, which are nominal (see `ACCOUNT`).
        let same_rights = same_rights || (path.is_empty() && is_dir);
        let readonly = match self.backend.is_readonly(target) {
            Ok(r) => r,
            Err(e) => return Err(self.undo(made, e)),
        };
        if !same_rights && readonly && want & (pr::WRITE | pr::CREATE) != 0 {
            return Err(self.undo(made, denied));
        }
        if !same_rights && !is_dir && want & (pr::ENUMERATE | pr::CREATE) != 0 {
            return Err(self.undo(made, status::BAD_REQUEST));
        }
        if fl & flags::TRUNCATE != 0 && (is_dir || want & pr::WRITE == 0) {
            return Err(self.undo(made, status::BAD_REQUEST));
        }
        // APPEND is a flag of the stream and means writing (STR9)
        if fl & flags::APPEND != 0 && (is_dir || want & pr::WRITE == 0) {
            return Err(self.undo(made, status::BAD_REQUEST));
        }
        // (OD426: a file that runs is not opened for writing, nor cut by the open. The server makes every exec File itself, one request at a time, so none can be made between
        // here and the lender's count)
        if kind == Kind::File
            && (fl & flags::TRUNCATE != 0 || (data && want & pr::WRITE != 0))
            && self.backend.exec_files(target) > 0
        {
            return Err(self.undo(made, status::TEXT_BUSY));
        }
        // The handle the client makes its stream from (STR17), answered before the connection so that a refusal leaves nothing to end; the effects of an open that must not be
        // done twice come after this check, as the connection's does. A lender counted for it is given back if the connection is not made.
        let mut stream = None;
        let mut lent = Lent::None;
        // (the room to note a writer's connection, before the lender is counted: a connection that is made has its entry)
        if data && want & pr::WRITE != 0 && self.write_conns.reserve(1).is_err() {
            return Err(self.undo(made, no_memory()));
        }
        if data && kind == Kind::File && self.backend.before_reply() == Outcome::Proceed {
            match self
                .backend
                .open_data(&ext, target, want, fl & flags::APPEND != 0)
            {
                Ok(Some((h, l))) => (stream, lent) = (Some(h), l),
                Ok(None) => {}
                Err(st) => return Err(self.undo(made, st)),
            }
        }
        let key = match self.add_conn_lent(account, endpoint, target, want, is_dir, ext, lent) {
            Ok(key) => key,
            Err(st) => {
                if let Some(h) = stream {
                    self.link.close_handle(h);
                }
                self.backend.unlend(target, lent);
                return Err(self.undo(made, st));
            }
        };
        if kind == Kind::Socket {
            if let Some(c) = self.link.conn_mut(key) {
                c.role = Role::NodeOnly;
            }
        }
        // Truncate last: nothing destructive happens unless the open succeeds.
        // (a file this open made is empty: truncating it could only refuse an open that has made a file)
        if fl & flags::TRUNCATE != 0 && made.is_none() {
            if let Err(st) = self.backend.set_size(target, 0) {
                if let Some(h) = stream {
                    self.link.close_handle(h);
                }
                self.close_conn(key);
                return Err(OpenErr::After(st));
            }
        }
        Ok((kind_byte(kind), stream))
    }

    /// A node made for an open that is refused must not linger. Allocates nothing of its own: it is called when memory is what ran out.
    fn undo(&mut self, made: Option<(B::Node, &[u8], B::Node)>, st: i32) -> OpenErr {
        if let Some((parent, name, node)) = made {
            self.backend.uncreate(parent, name, node);
        }
        OpenErr::Before(st)
    }
}

/// Why an open failed: before a connection took the state it made (the state goes back), or after (it went with the connection).
enum OpenErr {
    Before(i32),
    After(i32),
}

impl From<i32> for OpenErr {
    fn from(st: i32) -> OpenErr {
        OpenErr::Before(st)
    }
}

/// Read a flag and clear it.
fn std_take(f: &mut bool) -> bool {
    core::mem::replace(f, false)
}
