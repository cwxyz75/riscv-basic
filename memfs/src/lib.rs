//! The memory filesystem's tree (S4-SPEC section 7), with no I/O: directories as ordered
//! maps, files whose bytes live in a `Store` (the heap's chunks, or a VMO per file, T16), boot-image files as read-only `(offset, length)` extents,
//! quota accounting, read-only subtrees, and reference counts so a node that is unlinked while
//! a connection has it open lives on until the last connection lets go. `no_std`,
//! `forbid(unsafe_code)`, host-tested against an independent path-keyed model.
//!
//! Step 0 of the disk filesystem (FS-SPEC section 9.1) adds, as the reference every other implementation must match:
//! a parent link and a modification time on every node, typed **attributes**, volume-wide **indexes** with back-fill,
//! **queries** filtered to a subtree, and **symlinks** that are never followed here.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod store;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

pub use store::{ChunkStore, PagedFile, PagedStore, Store, StoreError, Vmos, CHUNK, PAGE};

pub type NodeId = u32;

/// A principal that pays for file bytes (T294): the server's whole pool, or an account below it. Files belong to the owner that was acting when
/// they were created, and its bytes count against its limit and every ancestor's; when it is gone they pass to the nearest living owner above it (OD198).
pub type OwnerId = u32;

/// The owner of the server's whole pool: its limit is unlimited until `Fs::set_held_limit`.
pub const ROOT_OWNER: OwnerId = 0;

/// The root directory.
pub const ROOT: NodeId = 0;

/// Server-wide ceilings (S4-SPEC section 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_nodes: usize,
    /// Bytes of file data in all files together.
    pub max_bytes: usize,
    /// Bytes in one file.
    pub max_file: usize,
    /// Bytes of bookkeeping (names and per-node overhead) in the whole tree: names are client
    /// data too, and 8192 nodes with 255-byte names are megabytes.
    pub max_meta: usize,
}

/// One owner's file bytes (T294). It lives while it is *living*: a connection holds it, or an owner opened under it is living. When it stops
/// being so, its files and their charge pass to the nearest living owner above it (OD198), and it is gone.
struct Owner {
    parent: Option<OwnerId>,
    /// Bytes of file data its files may hold, children's included.
    limit: usize,
    used: usize,
    /// Connections holding it (the caller of `owner_open` is the first, until it releases it).
    conns: u32,
    /// Living owners opened directly under it.
    kids: u32,
}

/// What a node costs against `max_meta` beyond its name.
const NODE_OVERHEAD: usize = 96;

/// Longest attribute name and value (FS-SPEC 9.1), longest indexable value, most indexes, most results of one query and
/// longest symlink target.
pub const MAX_ATTR_NAME: usize = 255;
pub const MAX_ATTR_VALUE: usize = 1024;
pub const MAX_INDEX_VALUE: usize = 255;
pub const MAX_INDEXES: usize = 16;
pub const MAX_QUERY: usize = 1000;
pub const MAX_LINK_TARGET: usize = 1024;
/// What an attribute costs against `max_meta` beyond its name and value, and an index beyond its name.
const ATTR_OVERHEAD: usize = 32;
const INDEX_OVERHEAD: usize = 64;
/// The built-in indexes: always present, no `MakeIndex`; their names are not available to attributes.
pub const BUILTIN_NAME: &[u8] = b"name";
pub const BUILTIN_SIZE: &[u8] = b"size";
pub const BUILTIN_MTIME: &[u8] = b"mtime";

/// The type of an attribute value (and of an index over it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AttrType {
    Bytes = 0,
    /// Valid UTF-8.
    Text = 1,
    /// Exactly 8 bytes, little-endian.
    U64 = 2,
    /// Exactly 8 bytes, little-endian, two's complement.
    I64 = 3,
}

impl AttrType {
    pub fn from_code(c: u8) -> Option<AttrType> {
        Some(match c {
            0 => AttrType::Bytes,
            1 => AttrType::Text,
            2 => AttrType::U64,
            3 => AttrType::I64,
            _ => return None,
        })
    }

    /// Check `value` against the type and return its **index key**: `U64` big-endian, `I64` big-endian with the sign bit
    /// flipped (so signed order is bytewise order), `Bytes` and `Text` as they are.
    pub fn key(self, value: &[u8]) -> Result<Vec<u8>, Error> {
        match self {
            AttrType::Bytes => Ok(value.to_vec()),
            AttrType::Text => core::str::from_utf8(value)
                .map(|_| value.to_vec())
                .map_err(|_| Error::BadValue),
            AttrType::U64 => {
                let b: [u8; 8] = value.try_into().map_err(|_| Error::BadValue)?;
                Ok(u64::from_le_bytes(b).to_be_bytes().to_vec())
            }
            AttrType::I64 => {
                let b: [u8; 8] = value.try_into().map_err(|_| Error::BadValue)?;
                Ok((i64::from_le_bytes(b) as u64 ^ (1 << 63))
                    .to_be_bytes()
                    .to_vec())
            }
        }
    }
}

/// A query's term on an index key (FS-SPEC 9.1): equality, or a range with the lower bound inclusive and the upper
/// bound exclusive, either optional. The values are given as raw attribute values of the index's type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Term {
    Eq(Vec<u8>),
    Range {
        lo: Option<Vec<u8>>,
        hi: Option<Vec<u8>>,
    },
}

/// One query result: the node, its key, and its path relative to the directory queried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub id: NodeId,
    pub key: Vec<u8>,
    pub path: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryResult {
    pub hits: Vec<Hit>,
    /// There were more matches than `max`.
    pub more: bool,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_nodes: 8192,
            max_bytes: 8 * 1024 * 1024,
            max_file: 4 * 1024 * 1024,
            max_meta: 2 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// A read-only file whose bytes are an extent of the boot image.
    Image,
    /// A symbolic link: a relative target that nothing here ever follows.
    Symlink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NotFound,
    Exists,
    NotEmpty,
    IsDirectory,
    NotDirectory,
    /// The node-count or total-bytes quota.
    Quota,
    /// One file would exceed its size limit.
    TooBig,
    /// A read-only node or a read-only directory.
    ReadOnly,
    /// A name that is empty, too long, `.`/`..`, or contains `/` or NUL.
    BadName,
    /// A name that is not valid UTF-8 or has a control character (FS-SPEC F6): `EILSEQ`.
    BadEncoding,
    /// An offset or length that overflows.
    BadRange,
    /// A directory cannot be moved into itself or below itself; `read` or `write` of a symlink.
    Invalid,
    /// No attribute of that name.
    NoAttr,
    /// No index of that name.
    NoIndex,
    /// An attribute value or query term that does not fit its type, or is too long.
    BadValue,
    /// A symlink target that is malformed, absolute, or could climb above the connection root.
    BadTarget,
    /// A shrink the store refuses because a process holds the tail of the file mapped (NT's `STATUS_USER_MAPPED_FILE`, T16).
    Busy,
}

/// Owners alive at once: the table of owners is `max_nodes` plus this (a living owner is held by a connection or by a living owner under
/// it, so the connections bound it; the node limit is a round bound that no number of connections' accounts need reach).
pub const OWNER_SPARE: usize = 1024;

/// The owner of nodes made when the owner asked for is gone: it has no room, and nothing is charged to it.
const NO_OWNER: OwnerId = OwnerId::MAX;

/// What a file of `len` bytes holds: whole chunks. Every owner's quota counts this, not the length (T294: a one-byte file holds a chunk, and
/// the server's memory is what it holds). `Limits::max_bytes` stays a count of lengths, as doofs's is.
fn held(len: usize) -> usize {
    len.div_ceil(CHUNK).saturating_mul(CHUNK)
}

/// `held`, for a file a store object of which has been handed out: at least one chunk.
fn held_of(len: usize, pinned: bool) -> usize {
    if pinned {
        held(len).max(CHUNK)
    } else {
        held(len)
    }
}

enum Data<F> {
    /// A regular file: its length, and what its store keeps of it.
    File {
        len: usize,
        file: F,
    },
    Dir(BTreeMap<Vec<u8>, NodeId>),
    Image {
        offset: u64,
        len: u64,
    },
    Symlink(Vec<u8>),
}

struct Node<F> {
    /// Name length plus overhead, charged to `max_meta` while the node lives.
    cost: usize,
    data: Data<F>,
    /// Directory entries that name this node (0 once unlinked, 1 while linked).
    links: u32,
    /// Open connections holding this node.
    refs: u32,
    readonly: bool,
    /// The directory that holds the entry that names this node (the root's is itself): one entry per node, no hard links.
    parent: NodeId,
    /// The name of the entry in `parent` that names this node (empty for the root), so that a node's name is one read and not a search of its
    /// parent's entries (a query asks for it of every node: T192).
    name: Vec<u8>,
    /// Wall-clock time of the last content change (FS-SPEC 9.1).
    mtime: u64,
    /// Attributes: name to (type, value).
    attrs: BTreeMap<Vec<u8>, (AttrType, Vec<u8>)>,
    /// Bytes of attributes charged to `max_meta`.
    attr_cost: usize,
    /// Who pays for this file's bytes (the acting owner when it was made).
    owner: OwnerId,
    /// A handle to the file's store object has been handed out (`share_file`): the file then holds, and is charged, at least one chunk, so a
    /// client cannot hold a store object per empty file for nothing (the object costs the server memory whatever the file's length).
    pinned: bool,
}

pub struct Fs<S: Store = ChunkStore> {
    limits: Limits,
    store: S,
    nodes: Vec<Option<Node<S::File>>>,
    free: Vec<NodeId>,
    live: usize,
    bytes: usize,
    meta: usize,
    /// The wall clock the server last gave (`set_time`).
    now: u64,
    /// User indexes: attribute name to type.
    indexes: BTreeMap<Vec<u8>, AttrType>,
    /// The owners of file bytes, the root owner (the pool) first.
    owners: Vec<(OwnerId, Owner)>,
    next_owner: OwnerId,
    /// The owner new nodes are made for (`set_actor`).
    actor: OwnerId,
}

fn store_error(e: StoreError) -> Error {
    match e {
        StoreError::NoMemory => Error::Quota,
        StoreError::Busy => Error::Busy,
    }
}

/// The file-system error for a name the rule refuses.
pub fn name_error(e: proto::file::PathError) -> Error {
    match e {
        proto::file::PathError::BadEncoding => Error::BadEncoding,
        _ => Error::BadName,
    }
}

fn check_name(n: &[u8]) -> Result<(), Error> {
    proto::file::valid_name(n).map_err(name_error)
}

impl Fs<ChunkStore> {
    pub fn new(limits: Limits) -> Fs {
        Fs::with_store(limits, ChunkStore)
    }
}

impl<S: Store> Fs<S> {
    pub fn with_store(limits: Limits, store: S) -> Fs<S> {
        let root = Node {
            data: Data::Dir(BTreeMap::new()),
            links: 1,
            refs: 0,
            readonly: false,
            cost: 0,
            parent: ROOT,
            name: Vec::new(),
            mtime: 0,
            attrs: BTreeMap::new(),
            attr_cost: 0,
            owner: ROOT_OWNER,
            pinned: false,
        };
        let owners = alloc::vec![(
            ROOT_OWNER,
            Owner {
                parent: None,
                limit: usize::MAX,
                used: 0,
                conns: 1,
                kids: 0,
            },
        )];
        Fs {
            limits,
            store,
            nodes: alloc::vec![Some(root)],
            free: Vec::new(),
            live: 1,
            bytes: 0,
            meta: 0,
            now: 0,
            indexes: BTreeMap::new(),
            owners,
            next_owner: 1,
            actor: ROOT_OWNER,
        }
    }

    // ------------------------------------------------------------------------------------------------ owners of file bytes (T294)

    /// The most whole-chunk bytes the root owner (the server's whole pool) may hold; the pool is unlimited until this is set.
    pub fn set_held_limit(&mut self, limit: usize) {
        if let Some(o) = self.ow_mut(ROOT_OWNER) {
            o.limit = limit;
        }
    }

    /// A new owner under `parent` (a client account's), holding the new owner once (the caller releases it when it has made the connection that
    /// holds it): its own limit is `cap` bytes of whole chunks, or none of its own when `cap` is 0 (it is then held only by the owners above
    /// it, which it is charged to, so it can use all of their room, shared). The caller checks `cap` against its parent's. `Err(Quota)` when the
    /// table of owners is full (`MAX_OWNERS`) or has no memory for the record, `NotFound` for an owner that is gone.
    pub fn owner_open(&mut self, parent: OwnerId, cap: usize) -> Result<OwnerId, Error> {
        self.ow(parent).ok_or(Error::NotFound)?;
        let limit = if cap == 0 { usize::MAX } else { cap };
        let id = self.next_owner;
        // (an owner id is never reused, so a file's owner is never mistaken for a later one)
        let next = id.checked_add(1).ok_or(Error::Quota)?;
        // (ids only grow, so the table stays sorted by pushing; the room for the record is asked for, so no memory is not an abort)
        if self.owners.len() >= self.owner_cap() {
            return Err(Error::Quota);
        }
        self.owners.try_reserve(1).map_err(|_| Error::Quota)?;
        self.owners.push((
            id,
            Owner {
                parent: Some(parent),
                limit,
                used: 0,
                conns: 1,
                kids: 0,
            },
        ));
        self.next_owner = next;
        if let Some(p) = self.ow_mut(parent) {
            p.kids += 1;
        }
        Ok(id)
    }

    /// The most owners alive at once.
    pub fn owner_cap(&self) -> usize {
        self.limits.max_nodes.saturating_add(OWNER_SPARE)
    }

    fn ow(&self, id: OwnerId) -> Option<&Owner> {
        let i = self.owners.binary_search_by_key(&id, |e| e.0).ok()?;
        self.owners.get(i).map(|e| &e.1)
    }

    fn ow_mut(&mut self, id: OwnerId) -> Option<&mut Owner> {
        let i = self.owners.binary_search_by_key(&id, |e| e.0).ok()?;
        self.owners.get_mut(i).map(|e| &mut e.1)
    }

    /// One more hold on an owner (a connection).
    pub fn owner_hold(&mut self, id: OwnerId) {
        if let Some(o) = self.ow_mut(id) {
            o.conns += 1;
        }
    }

    /// Let go of an owner (a connection closes). An owner that nothing living holds any more is gone, and so is each owner above it that it
    /// was the last living thing under. Its files, and the bytes they are charged, pass to the nearest owner above that is still living
    /// (OD198: the way an orphaned process is given to its grandparent): the creator pays, as in Unix, and a file is never left with a dead
    /// owner's limit. Every owner above already counts those bytes, so the charge moves between no owners and nothing is counted twice.
    pub fn owner_release(&mut self, id: OwnerId) {
        let Some(o) = self.ow_mut(id) else {
            return;
        };
        o.conns = o.conns.saturating_sub(1);
        // the heir: the first owner on the way up that something living still holds (the root always is). (No allocation: this cannot fail.)
        let mut heir = id;
        while let Some(o) = self.ow(heir) {
            // (an owner above the first has its child on the way go: that one hold does not count)
            let going = u32::from(heir != id);
            match o.parent {
                Some(parent) if o.conns + o.kids.saturating_sub(going) == 0 => heir = parent,
                _ => break,
            }
        }
        if heir == id {
            return; // still living
        }
        // every file of an owner on the way (below the heir) passes to the heir
        for n in self.nodes.iter_mut().flatten() {
            let mut c = id;
            while c != heir {
                if n.owner == c {
                    n.owner = heir;
                    break;
                }
                c = match self.owners.binary_search_by_key(&c, |e| e.0) {
                    Ok(i) => self.owners[i].1.parent.unwrap_or(heir),
                    Err(_) => break,
                };
            }
        }
        // and they go
        let mut c = id;
        while c != heir {
            if self.actor == c {
                self.actor = NO_OWNER;
            }
            let Ok(i) = self.owners.binary_search_by_key(&c, |e| e.0) else {
                break;
            };
            let (_, gone) = self.owners.remove(i);
            let Some(parent) = gone.parent else {
                break;
            };
            if let Some(p) = self.ow_mut(parent) {
                p.kids = p.kids.saturating_sub(1);
            }
            c = parent;
        }
    }

    /// The owner that nodes made from now on belong to.
    pub fn set_actor(&mut self, id: OwnerId) {
        // (an owner that is gone is no owner: nothing is charged to it and no write under it has room)
        self.actor = if self.ow(id).is_some() { id } else { NO_OWNER };
    }

    /// `(used, limit)` of an owner's file bytes, its sub-owners' included.
    pub fn owner_usage(&self, id: OwnerId) -> Option<(usize, usize)> {
        self.ow(id).map(|o| (o.used, o.limit))
    }

    /// Owners alive, the root's included.
    pub fn owner_count(&self) -> usize {
        self.owners.len()
    }

    /// Would `grow` more bytes fit under `id` and every owner above it?
    fn owner_room(&self, id: OwnerId, grow: usize) -> bool {
        let mut cur = Some(id);
        while let Some(c) = cur {
            let Some(o) = self.ow(c) else {
                return false; // fail closed: an owner that is gone has no room
            };
            if o.used.checked_add(grow).is_none_or(|u| u > o.limit) {
                return false;
            }
            cur = o.parent;
        }
        true
    }

    fn owner_charge(&mut self, id: OwnerId, n: usize) {
        let mut cur = Some(id);
        while let Some(c) = cur {
            let Some(o) = self.ow_mut(c) else {
                return;
            };
            o.used += n;
            cur = o.parent;
        }
    }

    fn owner_credit(&mut self, id: OwnerId, n: usize) {
        let mut cur = Some(id);
        while let Some(c) = cur {
            let Some(o) = self.ow_mut(c) else {
                return;
            };
            o.used = o.used.saturating_sub(n);
            cur = o.parent;
        }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Live nodes (including unlinked ones that are still open).
    pub fn node_count(&self) -> usize {
        self.live
    }

    /// Bytes of file data (the sum of the files' lengths): what `Limits::max_bytes` counts. The owners' quotas count whole chunks instead.
    pub fn bytes_used(&self) -> usize {
        self.bytes
    }

    /// Bytes of name and node bookkeeping charged so far.
    pub fn meta_used(&self) -> usize {
        self.meta
    }

    /// Heap bytes the file data really occupies (capacity, not length): what the server's own
    /// memory use depends on.
    pub fn data_capacity(&self) -> usize {
        self.nodes
            .iter()
            .flatten()
            .map(|n| match &n.data {
                Data::File { file, .. } => self.store.capacity(file),
                _ => 0,
            })
            .sum()
    }

    fn node(&self, id: NodeId) -> Result<&Node<S::File>, Error> {
        self.nodes
            .get(id as usize)
            .and_then(|n| n.as_ref())
            .ok_or(Error::NotFound)
    }

    fn node_mut(&mut self, id: NodeId) -> Result<&mut Node<S::File>, Error> {
        self.nodes
            .get_mut(id as usize)
            .and_then(|n| n.as_mut())
            .ok_or(Error::NotFound)
    }

    pub fn kind(&self, id: NodeId) -> Result<Kind, Error> {
        Ok(match self.node(id)?.data {
            Data::File { .. } => Kind::File,
            Data::Dir(_) => Kind::Dir,
            Data::Image { .. } => Kind::Image,
            Data::Symlink(_) => Kind::Symlink,
        })
    }

    /// Size of a file or image extent in bytes (a directory has the number of its entries).
    pub fn size(&self, id: NodeId) -> Result<u64, Error> {
        Ok(match &self.node(id)?.data {
            Data::File { len, .. } => *len as u64,
            Data::Dir(m) => m.len() as u64,
            Data::Image { len, .. } => *len,
            Data::Symlink(t) => t.len() as u64,
        })
    }

    pub fn is_readonly(&self, id: NodeId) -> Result<bool, Error> {
        let n = self.node(id)?;
        Ok(n.readonly || matches!(n.data, Data::Image { .. }))
    }

    /// Mark a directory or file read-only: no entries may be created in or removed from a
    /// read-only directory, and a read-only file cannot be written. (Image files always are.)
    pub fn set_readonly(&mut self, id: NodeId) -> Result<(), Error> {
        self.node_mut(id)?.readonly = true;
        Ok(())
    }

    /// The entry called `name` in directory `dir`.
    pub fn lookup(&self, dir: NodeId, name: &[u8]) -> Result<NodeId, Error> {
        check_name(name)?;
        match &self.node(dir)?.data {
            Data::Dir(m) => m.get(name).copied().ok_or(Error::NotFound),
            _ => Err(Error::NotDirectory),
        }
    }

    /// Follow `components` from `start` (each must be a directory except the last).
    pub fn walk(&self, start: NodeId, components: &[&[u8]]) -> Result<NodeId, Error> {
        let mut at = start;
        for c in components {
            at = self.lookup(at, c)?;
        }
        Ok(at)
    }

    fn insert(
        &mut self,
        dir: NodeId,
        name: &[u8],
        data: Data<S::File>,
        extra: usize,
    ) -> Result<NodeId, Error> {
        check_name(name)?;
        {
            let d = self.node(dir)?;
            match &d.data {
                Data::Dir(m) => {
                    if m.contains_key(name) {
                        return Err(Error::Exists);
                    }
                }
                _ => return Err(Error::NotDirectory),
            }
            if d.readonly {
                return Err(Error::ReadOnly);
            }
            // A directory that was unlinked while a connection held it is an orphan: nothing may
            // be created in it (its children would outlive it and leak quota).
            if d.links == 0 {
                return Err(Error::NotFound);
            }
        }
        let cost = name.len() + NODE_OVERHEAD + extra;
        if self.live >= self.limits.max_nodes || self.meta + cost > self.limits.max_meta {
            return Err(Error::Quota);
        }
        let node = Node {
            cost,
            data,
            links: 1,
            refs: 0,
            readonly: false,
            parent: dir,
            name: name.to_vec(),
            mtime: self.now,
            attrs: BTreeMap::new(),
            attr_cost: 0,
            owner: self.actor,
            pinned: false,
        };
        let id = if let Some(id) = self.free.pop() {
            self.nodes[id as usize] = Some(node);
            id
        } else {
            self.nodes.try_reserve(1).map_err(|_| Error::Quota)?;
            self.nodes.push(Some(node));
            (self.nodes.len() - 1) as NodeId
        };
        self.live += 1;
        self.meta += cost;
        let now = self.now;
        let d = self.node_mut(dir)?;
        d.mtime = now;
        if let Data::Dir(m) = &mut d.data {
            m.insert(name.to_vec(), id);
        }
        Ok(id)
    }

    pub fn create_file(&mut self, dir: NodeId, name: &[u8]) -> Result<NodeId, Error> {
        let file = self.store.new_file();
        self.insert(dir, name, Data::File { len: 0, file }, 0)
    }

    pub fn mkdir(&mut self, dir: NodeId, name: &[u8]) -> Result<NodeId, Error> {
        self.insert(dir, name, Data::Dir(BTreeMap::new()), 0)
    }

    /// A read-only file whose contents are `len` bytes at `offset` of the boot image.
    pub fn add_image_file(
        &mut self,
        dir: NodeId,
        name: &[u8],
        offset: u64,
        len: u64,
    ) -> Result<NodeId, Error> {
        offset.checked_add(len).ok_or(Error::BadRange)?;
        self.insert(dir, name, Data::Image { offset, len }, 0)
    }

    /// The `(offset, length)` of an image file.
    pub fn image_extent(&self, id: NodeId) -> Result<(u64, u64), Error> {
        match self.node(id)?.data {
            Data::Image { offset, len } => Ok((offset, len)),
            Data::Dir(_) => Err(Error::IsDirectory),
            Data::File { .. } | Data::Symlink(_) => Err(Error::NotFound),
        }
    }

    /// Remove the entry `name` of `dir`. A directory must be empty. The node itself lives on
    /// while connections hold it.
    pub fn unlink(&mut self, dir: NodeId, name: &[u8]) -> Result<(), Error> {
        check_name(name)?;
        let target = {
            let d = self.node(dir)?;
            if d.readonly {
                return Err(Error::ReadOnly);
            }
            match &d.data {
                Data::Dir(m) => *m.get(name).ok_or(Error::NotFound)?,
                _ => return Err(Error::NotDirectory),
            }
        };
        if let Data::Dir(m) = &self.node(target)?.data {
            if !m.is_empty() {
                return Err(Error::NotEmpty);
            }
        }
        let now = self.now;
        let d = self.node_mut(dir)?;
        d.mtime = now;
        if let Data::Dir(m) = &mut d.data {
            m.remove(name);
        }
        self.node_mut(target)?.links = 0;
        self.collect(target);
        Ok(())
    }

    /// Move the entry `from_name` of `from_dir` to `to_dir` as `to_name` (`rename(2)`): an existing
    /// target is replaced if it is a file and the source is a file, or an empty directory and the
    /// source is a directory; the node (and so any open connection to it) is the same afterwards.
    /// Both directories must be writable. A directory cannot be moved below itself.
    pub fn rename(
        &mut self,
        from_dir: NodeId,
        from_name: &[u8],
        to_dir: NodeId,
        to_name: &[u8],
    ) -> Result<(), Error> {
        check_name(from_name)?;
        check_name(to_name)?;
        let src = self.lookup(from_dir, from_name)?;
        for d in [from_dir, to_dir] {
            let n = self.node(d)?;
            if !matches!(n.data, Data::Dir(_)) {
                return Err(Error::NotDirectory);
            }
            if n.readonly {
                return Err(Error::ReadOnly);
            }
            if n.links == 0 {
                return Err(Error::NotFound); // an orphaned directory takes no entries
            }
        }
        let dst = match self.lookup(to_dir, to_name) {
            Ok(id) => Some(id),
            Err(Error::NotFound) => None,
            Err(e) => return Err(e),
        };
        if dst == Some(src) {
            return Ok(()); // the same node under the same name: nothing to do
        }
        let src_is_dir = matches!(self.node(src)?.data, Data::Dir(_));
        if src_is_dir && self.is_within(src, to_dir)? {
            return Err(Error::Invalid);
        }
        let mut freed = 0;
        if let Some(d) = dst {
            match (&self.node(d)?.data, src_is_dir) {
                (Data::Dir(m), true) if !m.is_empty() => return Err(Error::NotEmpty),
                (Data::Dir(_), false) => return Err(Error::IsDirectory),
                (Data::Dir(_), true) => {}
                (_, true) => return Err(Error::NotDirectory),
                (_, false) => {}
            }
            freed = self.node(d)?.cost;
        }
        let old_cost = self.node(src)?.cost;
        // a symlink's cost includes its target, which a rename does not change
        let target_len = match &self.node(src)?.data {
            Data::Symlink(t) => t.len(),
            _ => 0,
        };
        let new_cost = to_name.len() + NODE_OVERHEAD + target_len;
        // the replaced target's cost comes back once nothing holds it (not before: a connection
        // may keep it alive), so count it only if it is freed at once
        let credit = match dst {
            Some(d) if self.node(d)?.refs == 0 => freed,
            _ => 0,
        };
        if new_cost > old_cost && self.meta - credit + (new_cost - old_cost) > self.limits.max_meta
        {
            return Err(Error::Quota);
        }
        if let Some(d) = dst {
            if let Data::Dir(m) = &mut self.node_mut(to_dir)?.data {
                m.remove(to_name);
            }
            self.node_mut(d)?.links = 0;
            self.collect(d);
        }
        let now = self.now;
        let f = self.node_mut(from_dir)?;
        f.mtime = now;
        if let Data::Dir(m) = &mut f.data {
            m.remove(from_name);
        }
        let t = self.node_mut(to_dir)?;
        t.mtime = now;
        if let Data::Dir(m) = &mut t.data {
            m.insert(to_name.to_vec(), src);
        }
        self.meta = self.meta - old_cost + new_cost;
        let moved = self.node_mut(src)?;
        moved.cost = new_cost;
        moved.parent = to_dir;
        moved.name = to_name.to_vec();
        Ok(())
    }

    /// Is `target` the directory `root` itself or somewhere below it?
    fn is_within(&self, root: NodeId, target: NodeId) -> Result<bool, Error> {
        // (up from `target` by the parent links, one step per level: not a walk of everything below `root`, T192)
        let mut at = target;
        loop {
            if at == root {
                return Ok(true);
            }
            if at == ROOT {
                return Ok(false);
            }
            at = self.node(at)?.parent;
        }
    }

    /// A connection starts holding `id`.
    pub fn retain(&mut self, id: NodeId) -> Result<(), Error> {
        self.node_mut(id)?.refs += 1;
        Ok(())
    }

    /// A connection lets go; an unlinked node nobody holds is freed.
    pub fn release(&mut self, id: NodeId) {
        if let Ok(n) = self.node_mut(id) {
            n.refs = n.refs.saturating_sub(1);
        }
        self.collect(id);
    }

    fn collect(&mut self, id: NodeId) {
        let mut work = alloc::vec![id];
        while let Some(id) = work.pop() {
            let dead = matches!(self.nodes.get(id as usize), Some(Some(n)) if n.links == 0 && n.refs == 0)
                && id != ROOT;
            if !dead {
                continue;
            }
            if let Some(Some(n)) = self.nodes.get_mut(id as usize).map(|s| s.take()) {
                self.meta -= n.cost + n.attr_cost;
                match n.data {
                    Data::File { len, file } => {
                        self.owner_credit(n.owner, held_of(len, n.pinned));
                        self.bytes -= len;
                        self.store.discard(file, len);
                    }
                    // Defence in depth: whatever a dying directory still names dies with it.
                    Data::Dir(m) => {
                        for &child in m.values() {
                            if let Some(Some(c)) = self.nodes.get_mut(child as usize) {
                                c.links = 0;
                            }
                            work.push(child);
                        }
                    }
                    Data::Image { .. } | Data::Symlink(_) => {}
                }
            }
            self.free.push(id);
            self.live -= 1;
        }
    }

    /// Up to `len` bytes of a file at `offset` (fewer at the end; empty past it).
    pub fn read(&self, id: NodeId, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
        match &self.node(id)?.data {
            Data::File { len: flen, file } => self
                .store
                .read(
                    file,
                    *flen,
                    usize::try_from(offset).unwrap_or(usize::MAX),
                    len,
                )
                .ok_or(Error::Quota),
            Data::Dir(_) => Err(Error::IsDirectory),
            Data::Image { .. } => Err(Error::ReadOnly),
            Data::Symlink(_) => Err(Error::Invalid),
        }
    }

    /// Write `data` at `offset`, growing the file (a gap is zero-filled and counts against the
    /// quota). Nothing changes on error. Returns the bytes written.
    pub fn write(&mut self, id: NodeId, offset: u64, data: &[u8]) -> Result<usize, Error> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::BadRange)?;
        let n = self.node(id)?;
        let old_len = match &n.data {
            Data::Dir(_) => return Err(Error::IsDirectory),
            Data::Image { .. } => return Err(Error::ReadOnly),
            Data::Symlink(_) => return Err(Error::Invalid),
            Data::File { len, .. } => *len,
        };
        if n.readonly {
            return Err(Error::ReadOnly);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end = usize::try_from(end).map_err(|_| Error::TooBig)?;
        self.resize_for(id, end)?;
        let offset = offset as usize;
        let now = self.now;
        let Some(Some(node)) = self.nodes.get_mut(id as usize) else {
            return Err(Error::NotFound);
        };
        let written = match &mut node.data {
            Data::File { len, file } => self.store.write(file, *len, offset, data),
            _ => Ok(()),
        };
        if let Err(e) = written {
            // (a store that has the room it was just given does not fail here; if it does, the file goes back to its old length when it can)
            let _ = self.shrink_to(id, old_len);
            return Err(store_error(e));
        }
        self.node_mut(id)?.mtime = now;
        Ok(data.len())
    }

    /// Make the file `size` bytes long (zero-filled growth, truncating shrink).
    pub fn set_size(&mut self, id: NodeId, size: u64) -> Result<(), Error> {
        let n = self.node(id)?;
        match &n.data {
            Data::Dir(_) => return Err(Error::IsDirectory),
            Data::Image { .. } => return Err(Error::ReadOnly),
            Data::Symlink(_) => return Err(Error::Invalid),
            Data::File { .. } => {}
        }
        if n.readonly {
            return Err(Error::ReadOnly);
        }
        let size = usize::try_from(size).map_err(|_| Error::TooBig)?;
        if size > self.limits.max_file {
            return Err(Error::TooBig);
        }
        let cur = match &self.node(id)?.data {
            Data::File { len, .. } => *len,
            _ => 0,
        };
        let now = self.now;
        if size > cur {
            self.resize_for(id, size)?;
        } else {
            self.shrink_to(id, size)?;
        }
        self.node_mut(id)?.mtime = now;
        Ok(())
    }

    /// Shorten the file to `size` (at most its length): the store first (it may refuse, `Busy`), then the counts.
    fn shrink_to(&mut self, id: NodeId, size: usize) -> Result<(), Error> {
        let Some(Some(node)) = self.nodes.get_mut(id as usize) else {
            return Err(Error::NotFound);
        };
        let (owner, pinned) = (node.owner, node.pinned);
        let Data::File { len, file } = &mut node.data else {
            return Err(Error::IsDirectory);
        };
        let cur = *len;
        if size >= cur {
            return Ok(());
        }
        self.store.resize(file, cur, size).map_err(store_error)?;
        *len = size;
        self.bytes -= cur - size;
        self.owner_credit(owner, held_of(cur, pinned) - held_of(size, pinned));
        Ok(())
    }

    /// Grow the file to at least `new_len` bytes, checking limits before changing anything.
    fn resize_for(&mut self, id: NodeId, new_len: usize) -> Result<(), Error> {
        let cur = match &self.node(id)?.data {
            Data::File { len, .. } => *len,
            _ => return Err(Error::IsDirectory),
        };
        if new_len <= cur {
            return Ok(());
        }
        if new_len > self.limits.max_file {
            return Err(Error::TooBig);
        }
        if self.bytes + (new_len - cur) > self.limits.max_bytes {
            return Err(Error::Quota);
        }
        // the owner of the file pays, and so does every owner above it: for the whole chunks the file holds (T294), not its length
        let pinned = self.node(id)?.pinned;
        let grow = held_of(new_len, pinned) - held_of(cur, pinned);
        let owner = self.node(id)?.owner;
        if !self.owner_room(owner, grow) {
            return Err(Error::Quota);
        }
        if let Some(Some(node)) = self.nodes.get_mut(id as usize) {
            if let Data::File { len, file } = &mut node.data {
                self.store.resize(file, cur, new_len).map_err(store_error)?;
                *len = new_len;
            }
        }
        self.bytes += new_len - cur;
        self.owner_charge(owner, grow);
        Ok(())
    }

    /// Hand out the store's own object for file `id` (`GetVmo`, T16): `f` gets the store and the file's record and length and makes or finds the
    /// object. From the first call on the file is **pinned**: it holds, and its owner is charged, at least one chunk (`Quota` and nothing
    /// done when the owner has no room), credited when the node goes. `Err(IsDirectory)` for anything that is not a regular file (an image
    /// file's extent is `image_extent`).
    pub fn share_file<R>(
        &mut self,
        id: NodeId,
        f: impl FnOnce(&mut S, &mut S::File, usize) -> Result<R, StoreError>,
    ) -> Result<R, Error> {
        let node = self.node(id)?;
        let (owner, pinned) = (node.owner, node.pinned);
        let len = match &node.data {
            Data::File { len, .. } => *len,
            Data::Dir(_) => return Err(Error::IsDirectory),
            _ => return Err(Error::Invalid),
        };
        let grow = held_of(len, true) - held_of(len, pinned);
        if grow > 0 && !self.owner_room(owner, grow) {
            return Err(Error::Quota);
        }
        let Some(Some(Node {
            data: Data::File { file, .. },
            ..
        })) = self.nodes.get_mut(id as usize)
        else {
            return Err(Error::NotFound);
        };
        let r = f(&mut self.store, file, len).map_err(store_error)?;
        if grow > 0 {
            self.owner_charge(owner, grow);
        }
        if let Some(Some(node)) = self.nodes.get_mut(id as usize) {
            node.pinned = true;
        }
        Ok(r)
    }

    /// The store itself (a server's own view of what it holds).
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Every regular file's node, length and store record (a server's audit; the tests').
    pub fn for_each_file(&self, mut f: impl FnMut(NodeId, usize, &S::File)) {
        for (i, n) in self.nodes.iter().enumerate() {
            if let Some(Node {
                data: Data::File { len, file },
                ..
            }) = n
            {
                f(i as NodeId, *len, file);
            }
        }
    }

    pub fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    // ------------------------------------------------------------------------------------------------ step 0 (FS-SPEC 9.1)

    /// The wall clock the server gives (nanoseconds); later changes are stamped with it.
    pub fn set_time(&mut self, now: u64) {
        self.now = now;
    }

    /// The directory holding the entry that names `id` (the root's is itself).
    pub fn parent(&self, id: NodeId) -> Result<NodeId, Error> {
        Ok(self.node(id)?.parent)
    }

    /// The time of the last content change of `id`.
    pub fn mtime(&self, id: NodeId) -> Result<u64, Error> {
        Ok(self.node(id)?.mtime)
    }

    /// The name of `id` in its parent (none for the root).
    fn name_of(&self, id: NodeId) -> Option<Vec<u8>> {
        if id == ROOT {
            return None;
        }
        let n = self.node(id).ok()?;
        (n.links != 0).then(|| n.name.clone())
    }

    /// The path of `id` relative to `below` (components joined by `/`), if `id` is strictly below it and linked.
    fn path_below(&self, id: NodeId, below: NodeId) -> Option<Vec<u8>> {
        let mut parts: Vec<Vec<u8>> = Vec::new();
        let mut at = id;
        while at != below {
            let n = self.node(at).ok()?;
            if n.links == 0 || at == ROOT {
                return None;
            }
            parts.push(self.name_of(at)?);
            at = n.parent;
        }
        if parts.is_empty() {
            return None;
        }
        parts.reverse();
        Some(parts.join(&b'/'))
    }

    /// How many directories below `root` `dir` is (0 for `root` itself); `Invalid` if `dir` is not at or below it.
    pub fn depth_below(&self, dir: NodeId, root: NodeId) -> Result<usize, Error> {
        let mut at = dir;
        let mut depth = 0;
        while at != root {
            if at == ROOT {
                return Err(Error::Invalid);
            }
            at = self.node(at)?.parent;
            depth += 1;
        }
        Ok(depth)
    }

    fn check_attr_name(name: &[u8]) -> Result<(), Error> {
        if name.is_empty()
            || name.len() > MAX_ATTR_NAME
            || name.contains(&0)
            || name.contains(&b'/')
            || name == BUILTIN_NAME
            || name == BUILTIN_SIZE
            || name == BUILTIN_MTIME
        {
            return Err(Error::BadName);
        }
        proto::file::valid_text(name).map_err(name_error)
    }

    /// Set (replace) attribute `name` of `id`.
    pub fn attr_set(
        &mut self,
        id: NodeId,
        name: &[u8],
        ty: AttrType,
        value: &[u8],
    ) -> Result<(), Error> {
        Self::check_attr_name(name)?;
        if value.len() > MAX_ATTR_VALUE {
            return Err(Error::TooBig);
        }
        ty.key(value)?; // type and length
        let n = self.node(id)?;
        if n.readonly || matches!(n.data, Data::Image { .. }) {
            return Err(Error::ReadOnly);
        }
        if let Some(&it) = self.indexes.get(name) {
            if it == ty && value.len() > MAX_INDEX_VALUE {
                return Err(Error::TooBig);
            }
        }
        let new_cost = name.len() + value.len() + ATTR_OVERHEAD;
        let old_cost = n
            .attrs
            .get(name)
            .map_or(0, |(_, v)| name.len() + v.len() + ATTR_OVERHEAD);
        if new_cost > old_cost && self.meta + (new_cost - old_cost) > self.limits.max_meta {
            return Err(Error::Quota);
        }
        let node = self.node_mut(id)?;
        node.attrs.insert(name.to_vec(), (ty, value.to_vec()));
        node.attr_cost = node.attr_cost - old_cost + new_cost;
        self.meta = self.meta - old_cost + new_cost;
        Ok(())
    }

    pub fn attr_get(&self, id: NodeId, name: &[u8]) -> Result<(AttrType, Vec<u8>), Error> {
        Self::check_attr_name(name)?;
        self.node(id)?.attrs.get(name).cloned().ok_or(Error::NoAttr)
    }

    pub fn attr_remove(&mut self, id: NodeId, name: &[u8]) -> Result<(), Error> {
        Self::check_attr_name(name)?;
        let n = self.node(id)?;
        if n.readonly || matches!(n.data, Data::Image { .. }) {
            return Err(Error::ReadOnly);
        }
        let node = self.node_mut(id)?;
        let (_, v) = node.attrs.remove(name).ok_or(Error::NoAttr)?;
        let cost = name.len() + v.len() + ATTR_OVERHEAD;
        node.attr_cost -= cost;
        self.meta -= cost;
        Ok(())
    }

    /// The attribute names of `id` in bytewise order.
    pub fn attr_list(&self, id: NodeId) -> Result<Vec<Vec<u8>>, Error> {
        Ok(self.node(id)?.attrs.keys().cloned().collect())
    }

    /// Create an index on attribute `name` of type `ty` and back-fill it. Nothing changes on error.
    pub fn make_index(&mut self, name: &[u8], ty: AttrType) -> Result<(), Error> {
        Self::check_attr_name(name)?;
        if self.indexes.contains_key(name) {
            return Err(Error::Exists);
        }
        if self.indexes.len() >= MAX_INDEXES {
            return Err(Error::Quota);
        }
        // the back-fill: every value of that type must be indexable
        for n in self.nodes.iter().flatten() {
            if let Some((t, v)) = n.attrs.get(name) {
                if *t == ty && v.len() > MAX_INDEX_VALUE {
                    return Err(Error::TooBig);
                }
            }
        }
        let cost = name.len() + INDEX_OVERHEAD;
        if self.meta + cost > self.limits.max_meta {
            return Err(Error::Quota);
        }
        self.meta += cost;
        self.indexes.insert(name.to_vec(), ty);
        Ok(())
    }

    /// The user indexes (name, type) in bytewise order. The built-in ones are not listed.
    pub fn indexes(&self) -> Vec<(Vec<u8>, AttrType)> {
        self.indexes.iter().map(|(n, t)| (n.clone(), *t)).collect()
    }

    /// The index key of `id` for index `index`, if it has one.
    fn key_of(&self, id: NodeId, index: &[u8], ty: AttrType) -> Option<Vec<u8>> {
        let n = self.node(id).ok()?;
        if index == BUILTIN_NAME {
            return self.name_of(id);
        }
        if index == BUILTIN_SIZE {
            return Some(self.size(id).ok()?.to_be_bytes().to_vec());
        }
        if index == BUILTIN_MTIME {
            return Some(n.mtime.to_be_bytes().to_vec());
        }
        let (t, v) = n.attrs.get(index)?;
        if *t != ty {
            return None;
        }
        ty.key(v).ok()
    }

    /// The live, linked nodes strictly below `dir` whose key in `index` matches `term`, ordered by `(key, id)`, strictly
    /// after `after` when given, at most `min(max, MAX_QUERY)` of them (FS-SPEC 9.1).
    pub fn query(
        &self,
        dir: NodeId,
        index: &[u8],
        term: &Term,
        after: Option<(&[u8], NodeId)>,
        max: usize,
    ) -> Result<QueryResult, Error> {
        if !matches!(self.node(dir)?.data, Data::Dir(_)) {
            return Err(Error::NotDirectory);
        }
        let ty = if index == BUILTIN_NAME {
            AttrType::Bytes
        } else if index == BUILTIN_SIZE || index == BUILTIN_MTIME {
            AttrType::U64
        } else {
            *self.indexes.get(index).ok_or(Error::NoIndex)?
        };
        // the term's values, as keys (the built-ins take their 8-byte values big-endian from a little-endian wire value)
        let enc = |v: &[u8]| -> Result<Vec<u8>, Error> { ty.key(v) };
        let (lo, hi, eq) = match term {
            Term::Eq(v) => (None, None, Some(enc(v)?)),
            Term::Range { lo, hi } => (
                lo.as_deref().map(enc).transpose()?,
                hi.as_deref().map(enc).transpose()?,
                None,
            ),
        };
        let mut found: Vec<(Vec<u8>, NodeId)> = Vec::new();
        for (i, slot) in self.nodes.iter().enumerate() {
            let id = i as NodeId;
            if slot.is_none() || id == ROOT || id == dir {
                continue;
            }
            let Some(key) = self.key_of(id, index, ty) else {
                continue;
            };
            let hit = match (&eq, &lo, &hi) {
                (Some(e), _, _) => &key == e,
                (None, l, h) => {
                    l.as_ref().is_none_or(|l| key >= *l) && h.as_ref().is_none_or(|h| key < *h)
                }
            };
            if !hit || self.path_below(id, dir).is_none() {
                continue;
            }
            if let Some((ak, aid)) = after {
                if (key.as_slice(), id) <= (ak, aid) {
                    continue;
                }
            }
            found.push((key, id));
        }
        found.sort();
        let max = max.min(MAX_QUERY);
        let more = found.len() > max;
        found.truncate(max);
        let hits = found
            .into_iter()
            .map(|(key, id)| Hit {
                id,
                key,
                path: self.path_below(id, dir).unwrap_or_default(),
            })
            .collect();
        Ok(QueryResult { hits, more })
    }

    /// Create the symlink `name` in `dir` with `target`. `root` is the connection root the link is created through
    /// (`dir` must be at or below it): the target may never climb above it (FS-SPEC 9.1).
    pub fn symlink(
        &mut self,
        dir: NodeId,
        name: &[u8],
        target: &[u8],
        root: NodeId,
    ) -> Result<NodeId, Error> {
        let depth = self.depth_below(dir, root)?;
        proto::file::check_link_target(target, depth).map_err(|_| Error::BadTarget)?;
        // (the target's bytes are charged like a name, in the same check as the rest of the cost: nothing changes on error)
        self.insert(dir, name, Data::Symlink(target.to_vec()), target.len())
    }

    /// The target of a symlink.
    pub fn read_link(&self, id: NodeId) -> Result<Vec<u8>, Error> {
        match &self.node(id)?.data {
            Data::Symlink(t) => Ok(t.clone()),
            Data::Dir(_) => Err(Error::IsDirectory),
            _ => Err(Error::Invalid),
        }
    }

    /// Entries of `dir` in bytewise name order, strictly after `after` (the last name the caller
    /// saw; `None` starts at the beginning), at most `max` of them.
    pub fn read_dir(
        &self,
        dir: NodeId,
        after: Option<&[u8]>,
        max: usize,
    ) -> Result<Vec<(Vec<u8>, Kind)>, Error> {
        let m = match &self.node(dir)?.data {
            Data::Dir(m) => m,
            _ => return Err(Error::NotDirectory),
        };
        let mut out = Vec::new();
        let iter: alloc::boxed::Box<dyn Iterator<Item = (&Vec<u8>, &NodeId)>> = match after {
            Some(a) => alloc::boxed::Box::new(
                m.range::<[u8], _>((core::ops::Bound::Excluded(a), core::ops::Bound::Unbounded)),
            ),
            None => alloc::boxed::Box::new(m.iter()),
        };
        for (name, id) in iter.take(max) {
            out.push((name.clone(), self.kind(*id)?));
        }
        Ok(out)
    }
}
