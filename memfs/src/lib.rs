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

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
#[cfg(any(test, feature = "model"))]
use core::cell::Cell;

pub use store::{ChunkStore, Lenders, PagedFile, PagedStore, Store, StoreError, Vmos, CHUNK, PAGE};

pub type NodeId = u32;

/// A principal that pays for file bytes (T294): the server's whole pool, or an account below it. Files belong to the owner that was acting when
/// they were created, and its bytes count against its limit and every ancestor's; when it is gone they pass to the nearest living owner above it (OD198).
pub type OwnerId = u64;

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
    /// The head of the list of the nodes charged to it (`Node::owner_next`), `NO_NODE` when it has none. A node is on exactly one list: its
    /// owner's, so the files of an owner that dies are found without a walk of every node (IOL7).
    first: NodeId,
    /// The head of the list of the nodes charged to it that may hold **spare grant** (`Node::spare_next`): bytes a file's writers were allowed to grow into and have
    /// not used (STR9). A node is on at most one list, its owner's. A file that is refused for want of room has the spare taken from the head of its owner's list, and then
    /// of each owner above it, before it is answered (the walk visits each node once and takes it off: a node is put back by the next grant it gets).
    spare_first: NodeId,
}

/// The owners of file bytes: a slab, a slot for each, with a free list. An owner's id is its slot (low 32 bits) and the slot's generation (high 32 bits),
/// so an id is never reused while the slot is (a file's owner is never mistaken for a later one) and every operation is O(1). Its growth is `try_reserve`,
/// so a heap that refuses leaves the table as it was and the caller answers `NoMemory`.
struct OwnerTable {
    slots: Vec<OwnerSlot>,
    /// The first free slot, `NO_SLOT` for none.
    free: u32,
    live: usize,
    /// The tests' heap that refuses: growth fails as `try_reserve` does when the allocator says no.
    #[cfg(any(test, feature = "model"))]
    refuse_growth: bool,
}

struct OwnerSlot {
    gen: u32,
    /// The owner, or the next free slot (as `Err`).
    state: Result<Owner, u32>,
}

const NO_SLOT: u32 = u32::MAX;

impl OwnerTable {
    fn new() -> OwnerTable {
        OwnerTable {
            slots: Vec::new(),
            free: NO_SLOT,
            live: 0,
            #[cfg(any(test, feature = "model"))]
            refuse_growth: false,
        }
    }

    fn split(id: OwnerId) -> (usize, u32) {
        (id as u32 as usize, (id >> 32) as u32)
    }

    fn get(&self, id: OwnerId) -> Option<&Owner> {
        let (i, gen) = Self::split(id);
        match self.slots.get(i) {
            Some(OwnerSlot {
                gen: g,
                state: Ok(o),
            }) if *g == gen => Some(o),
            _ => None,
        }
    }

    fn get_mut(&mut self, id: OwnerId) -> Option<&mut Owner> {
        let (i, gen) = Self::split(id);
        match self.slots.get_mut(i) {
            Some(OwnerSlot {
                gen: g,
                state: Ok(o),
            }) if *g == gen => Some(o),
            _ => None,
        }
    }

    /// Add an owner: its id, or `NoMemory` (nothing changed) when the table cannot grow, `Quota` when the slots are used up.
    fn insert(&mut self, o: Owner) -> Result<OwnerId, Error> {
        if self.free != NO_SLOT {
            let i = self.free as usize;
            let slot = &mut self.slots[i];
            let Err(next) = slot.state else {
                return Err(Error::Invalid);
            };
            self.free = next;
            slot.state = Ok(o);
            self.live += 1;
            return Ok((u64::from(slot.gen) << 32) | i as u64);
        }
        let i = u32::try_from(self.slots.len())
            .ok()
            .filter(|&i| i != NO_SLOT)
            .ok_or(Error::Quota)?;
        #[cfg(any(test, feature = "model"))]
        if self.refuse_growth {
            return Err(Error::NoMemory);
        }
        self.slots.try_reserve(1).map_err(|_| Error::NoMemory)?;
        self.slots.push(OwnerSlot {
            gen: 0,
            state: Ok(o),
        });
        self.live += 1;
        Ok(u64::from(i))
    }

    fn remove(&mut self, id: OwnerId) -> Option<Owner> {
        self.get(id)?;
        let (i, _) = Self::split(id);
        let slot = &mut self.slots[i];
        let Ok(o) = core::mem::replace(&mut slot.state, Err(NO_SLOT)) else {
            return None;
        };
        self.live -= 1;
        // (a slot whose generation would wrap is retired: its ids are never made again)
        match slot.gen.checked_add(1) {
            Some(g) => {
                slot.gen = g;
                slot.state = Err(self.free);
                self.free = i as u32;
            }
            None => slot.state = Err(NO_SLOT),
        }
        Some(o)
    }

    fn len(&self) -> usize {
        self.live
    }
}

/// No node: the end of an owner's list.
const NO_NODE: NodeId = NodeId::MAX;

/// What a node costs against `max_meta` beyond its name: its record, the two links of its owner's list (16 bytes) and its three built-in index entries.
const NODE_OVERHEAD: usize = 96 + OWNER_LINK_BYTES;
/// The two links of a node's place on its owner's list.
const OWNER_LINK_BYTES: usize = 16;
/// What an entry of a user index costs beyond its key and the node's id (8 bytes), charged to the node's attribute cost.
const INDEX_ENTRY_OVERHEAD: usize = 32;
/// The most work one `query` call does: index entries examined plus parent-walk steps (16 pages' worth of `MAX_QUERY`; doofs's figure) and, so that
/// a call always makes progress, the rest of its first entry's walk. A call that spends it answers the hits so far with a resume cursor. A bound on
/// one call's work, not a count of anything in the tree.
pub const QUERY_BUDGET: usize = 16 * MAX_QUERY;

/// Longest attribute name and value (FS-SPEC 9.1), longest indexable value, most indexes, most results of one query.
pub const MAX_ATTR_NAME: usize = 255;
/// An attribute value of at most 4 KiB (owner, 2026-12-15, OD410: ext4's practical figure; the wire carries it in one message).
pub const MAX_ATTR_VALUE: usize = 4096;
pub const MAX_INDEX_VALUE: usize = 255;
pub const MAX_QUERY: usize = 1000;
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
    /// There were more matches than `max`, or the call's work budget ran out.
    pub more: bool,
    /// Set only when the budget stopped the call: the `(key, id)` of the last index entry examined, to ask again `after`. (When `max` stopped it,
    /// the last hit is the cursor.)
    pub resume: Option<(Vec<u8>, NodeId)>,
}

/// One entry of an index: the node's key and its id, in `(key, id)` order.
type Entry = (Vec<u8>, NodeId);

/// How one parent walk of a query ended.
enum Walk {
    /// The node is not below the directory (or is unlinked).
    Outside,
    /// The call's budget ran out before the walk ended.
    OutOfBudget,
    /// The path relative to the directory.
    Below(Vec<u8>),
}

impl Limits {
    /// Linux's tmpfs defaults for a machine of `ram_pages` 4 KiB pages (OD410): `size` is half of RAM (a file may be all of it) and `nr_inodes` is half of
    /// RAM's pages. The names and per-node overhead are memory of the same heap, so `max_meta` is half of RAM too: the heap and the server's job refuse
    /// first if the data has used it.
    pub fn for_ram(ram_pages: u64) -> Limits {
        let to_usize = |v: u64| usize::try_from(v).unwrap_or(usize::MAX);
        let bytes = to_usize(ram_pages.saturating_mul(PAGE as u64) / 2);
        Limits {
            max_nodes: to_usize(ram_pages / 2),
            max_bytes: bytes,
            max_file: bytes,
            max_meta: bytes,
        }
    }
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
    /// A bound local socket (SKT6, OD434): a node that holds one handle, the write end of the socket's channel.
    Socket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NotFound,
    Exists,
    NotEmpty,
    IsDirectory,
    NotDirectory,
    /// One of the `Limits` figures: the node count, the total bytes or the metadata bytes.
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
    /// The heap (or the creating job's quota) refused memory the operation needed (OD409 (7)): not a `Limits` figure, which is `Quota`.
    NoMemory,
}

/// The handle of a socket node that has none: a node whose making failed (never a handle the kernel gives).
const NO_HANDLE: u64 = u64::MAX;

/// The owner of nodes made when the owner asked for is gone: it has no room, and nothing is charged to it.
const NO_OWNER: OwnerId = OwnerId::MAX;

/// What a file of `len` bytes holds: whole chunks. Every owner's quota counts this, not the length (T294: a one-byte file holds a chunk, and
/// the server's memory is what it holds). `Limits::max_bytes` stays a count of lengths, as doofs's is.
fn held(len: usize) -> usize {
    len.div_ceil(CHUNK).saturating_mul(CHUNK)
}

/// What a file of `len` bytes with `grant` bytes granted to its writers is charged for: the larger (STR9).
fn eff(len: usize, grant: usize) -> usize {
    len.max(grant)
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
    /// A socket node: its type (`proto::file::sock`), the handle the server keeps (taken when the node goes: `Fs::take_dead_handle`) and the tag the server watches
    /// it by when the owner's end closing is to remove the node.
    Socket {
        ty: u8,
        handle: u64,
        tag: Option<u64>,
    },
}

/// What a socket node's handle is charged to the account that made the node (a kernel object of the server's job that the account's program caused, as a lender is: STR17).
pub const SOCKET_COST: usize = 1024;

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
    /// The neighbours on the owner's list of nodes (`NO_NODE` at an end, and for a node of no owner).
    owner_prev: NodeId,
    owner_next: NodeId,
    /// A handle to the file's store object has been handed out (`share_file`): the file then holds, and is charged, at least one chunk, so a
    /// client cannot hold a store object per empty file for nothing (the object costs the server memory whatever the file's length).
    pinned: bool,
    /// What the objects that hold this file outside the server (streams, views, mappings) are charged to the file's owner (`set_hold_cost`, STR9): the server's own
    /// kernel objects for them are in its job, and the account whose file it is pays for them.
    hold_cost: usize,
    /// The end, in bytes, the file's writers may grow it to without asking the server (STR9: the limit the kernel's VMO has, as the tree knows it; a multiple of
    /// `CHUNK`, 0 for none). The tree charges `max(len, grant)`: what was allowed is paid for before it is used, so that no write needs a message and no account
    /// passes its limit by more than a chunk for each open file. While the file has writers `len` is the length the tree last looked at (`observe`), no more than
    /// `grant` or the length of a cut or a growth the server made itself.
    grant: usize,
    /// The neighbours on the owner's list of nodes with spare grant (`NO_NODE` at an end), and whether the node is on it.
    spare_prev: NodeId,
    spare_next: NodeId,
    spared: bool,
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
    /// The owners of file bytes, the root owner (the pool) among them.
    owners: OwnerTable,
    /// The built-in indexes, `(key, node)` of every node but the root: the node's name, its size and its modification time (the last two
    /// as 8 bytes, big-endian), and the user indexes, by attribute name. `query` is a range of one of them.
    name_set: BTreeSet<Entry>,
    size_set: BTreeSet<Entry>,
    mtime_set: BTreeSet<Entry>,
    index_sets: BTreeMap<Vec<u8>, BTreeSet<Entry>>,
    /// Bytes of `meta` that are the user-index entries (`entry_cost`): memory of this tree's own structures.
    entry_meta: usize,
    /// The nodes that have an attribute of each name: a `make_index` visits those and no others.
    attr_nodes: BTreeMap<Vec<u8>, BTreeSet<NodeId>>,
    /// Work counted for the tests of the step bounds: nodes visited by `owner_release`, entries and parent steps visited by `query`.
    #[cfg(any(test, feature = "model"))]
    steps: Cell<u64>,
    /// The owner new nodes are made for (`set_actor`).
    actor: OwnerId,
    /// How many socket nodes are live, and the handles of those that are gone, not yet taken (`take_dead_handle`). The vector's room is made when a socket node is,
    /// for every live one, so that a node's removal never needs memory.
    sockets: usize,
    dead: Vec<u64>,
}

/// What an index entry of `key` costs: the key, the node's id and the set's own overhead.
fn entry_cost(key: &[u8]) -> usize {
    key.len() + 8 + INDEX_ENTRY_OVERHEAD
}

/// The size a node reports (and the built-in `size` index keys): a file's length, a directory's entry count, an image's extent, a link's target.
fn node_size<F>(n: &Node<F>) -> u64 {
    match &n.data {
        Data::File { len, .. } => *len as u64,
        Data::Dir(m) => m.len() as u64,
        Data::Image { len, .. } => *len,
        Data::Symlink(t) => t.len() as u64,
        Data::Socket { .. } => 0,
    }
}

fn store_error(e: StoreError) -> Error {
    match e {
        StoreError::NoMemory => Error::NoMemory,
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
            owner_prev: NO_NODE,
            owner_next: NO_NODE,
            pinned: false,
            grant: 0,
            spare_prev: NO_NODE,
            hold_cost: 0,
            spare_next: NO_NODE,
            spared: false,
        };
        let mut owners = OwnerTable::new();
        // (the first slot: the root owner's id is 0)
        let _ = owners.insert(Owner {
            parent: None,
            limit: usize::MAX,
            used: 0,
            conns: 1,
            kids: 0,
            first: ROOT,
            spare_first: NO_NODE,
        });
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
            name_set: BTreeSet::new(),
            size_set: BTreeSet::new(),
            mtime_set: BTreeSet::new(),
            index_sets: BTreeMap::new(),
            entry_meta: 0,
            attr_nodes: BTreeMap::new(),
            #[cfg(any(test, feature = "model"))]
            steps: Cell::new(0),
            actor: ROOT_OWNER,
            sockets: 0,
            dead: Vec::new(),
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
    /// it, which it is charged to, so it can use all of their room, shared). The caller checks `cap` against its parent's. The table of owners has
    /// no ceiling of its own (a living owner is held by a connection, which the accounts bound): `NotFound` for an owner that is gone, `NoMemory` when
    /// the table cannot grow (nothing changed).
    pub fn owner_open(&mut self, parent: OwnerId, cap: usize) -> Result<OwnerId, Error> {
        self.ow(parent).ok_or(Error::NotFound)?;
        let limit = if cap == 0 { usize::MAX } else { cap };
        // (the table grows by a reservation that can fail: nothing is changed then, and the answer is `NoMemory`)
        let id = self.owners.insert(Owner {
            parent: Some(parent),
            limit,
            used: 0,
            conns: 1,
            kids: 0,
            first: NO_NODE,
            spare_first: NO_NODE,
        })?;
        if let Some(p) = self.ow_mut(parent) {
            p.kids += 1;
        }
        Ok(id)
    }

    fn ow(&self, id: OwnerId) -> Option<&Owner> {
        self.owners.get(id)
    }

    fn ow_mut(&mut self, id: OwnerId) -> Option<&mut Owner> {
        self.owners.get_mut(id)
    }

    /// Put node `id` at the head of `owner`'s list (a node of an owner that is not living is on no list).
    fn list_link(&mut self, id: NodeId, owner: OwnerId) {
        let first = match self.owners.get_mut(owner) {
            Some(o) => core::mem::replace(&mut o.first, id),
            None => NO_NODE,
        };
        if let Some(Some(n)) = self.nodes.get_mut(id as usize) {
            n.owner_prev = NO_NODE;
            n.owner_next = first;
        }
        if first != NO_NODE {
            if let Some(Some(f)) = self.nodes.get_mut(first as usize) {
                f.owner_prev = id;
            }
        }
    }

    /// Take a node that has been removed from `self.nodes` (its `owner`, `prev` and `next` as it was) off its owner's list.
    fn list_unlink(&mut self, owner: OwnerId, prev: NodeId, next: NodeId) {
        if prev != NO_NODE {
            if let Some(Some(p)) = self.nodes.get_mut(prev as usize) {
                p.owner_next = next;
            }
        } else if let Some(o) = self.owners.get_mut(owner) {
            o.first = next;
        }
        if next != NO_NODE {
            if let Some(Some(x)) = self.nodes.get_mut(next as usize) {
                x.owner_prev = prev;
            }
        }
    }

    /// Take a node that has been removed from `self.nodes` (or is being taken off) off its owner's list of nodes with spare grant.
    fn spare_unlink(&mut self, owner: OwnerId, prev: NodeId, next: NodeId) {
        if prev != NO_NODE {
            if let Some(Some(p)) = self.nodes.get_mut(prev as usize) {
                p.spare_next = next;
            }
        } else if let Some(o) = self.owners.get_mut(owner) {
            o.spare_first = next;
        }
        if next != NO_NODE {
            if let Some(Some(x)) = self.nodes.get_mut(next as usize) {
                x.spare_prev = prev;
            }
        }
    }

    /// Put the node on its owner's list of nodes with spare grant exactly when it has some: a grant that holds a whole chunk more than the length needs.
    fn spare_sync(&mut self, id: NodeId) {
        let Some(Some(n)) = self.nodes.get(id as usize) else {
            return;
        };
        let len = match &n.data {
            Data::File { len, .. } => *len,
            _ => return,
        };
        let wants = n.grant > held(len);
        let (owner, prev, next, on) = (n.owner, n.spare_prev, n.spare_next, n.spared);
        if wants == on {
            return;
        }
        if on {
            self.spare_unlink(owner, prev, next);
            if let Some(Some(n)) = self.nodes.get_mut(id as usize) {
                n.spared = false;
                n.spare_prev = NO_NODE;
                n.spare_next = NO_NODE;
            }
            return;
        }
        let first = match self.owners.get_mut(owner) {
            Some(o) => core::mem::replace(&mut o.spare_first, id),
            None => return,
        };
        if let Some(Some(n)) = self.nodes.get_mut(id as usize) {
            n.spared = true;
            n.spare_prev = NO_NODE;
            n.spare_next = first;
        }
        if first != NO_NODE {
            if let Some(Some(f)) = self.nodes.get_mut(first as usize) {
                f.spare_prev = id;
            }
        }
    }

    #[cfg(any(test, feature = "model"))]
    fn step(&self) {
        self.steps.set(self.steps.get() + 1);
    }

    #[cfg(not(any(test, feature = "model")))]
    fn step(&self) {}

    /// Make the table of owners refuse to grow, as a heap that has no memory does (the tests of `NoMemory`).
    #[cfg(any(test, feature = "model"))]
    pub fn refuse_owner_growth(&mut self, on: bool) {
        self.owners.refuse_growth = on;
    }

    /// The work counted so far: nodes visited by `owner_release`, index entries and parent steps visited by `query` (the tests of the step bounds).
    #[cfg(any(test, feature = "model"))]
    pub fn steps(&self) -> u64 {
        self.steps.get()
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
        // every owner on the way (below the heir) goes, and its files pass to the heir: only that owner's own list is walked (each node on it is
        // its own), then the whole list is put at the head of the heir's
        let mut c = id;
        while c != heir {
            if self.actor == c {
                self.actor = NO_OWNER;
            }
            let Some(gone) = self.owners.remove(c) else {
                break;
            };
            let (mut at, mut last) = (gone.first, NO_NODE);
            while at != NO_NODE {
                self.step();
                let Some(Some(n)) = self.nodes.get_mut(at as usize) else {
                    break;
                };
                n.owner = heir;
                last = at;
                at = n.owner_next;
            }
            if last != NO_NODE {
                let head = self.owners.get(heir).map_or(NO_NODE, |h| h.first);
                if let Some(Some(l)) = self.nodes.get_mut(last as usize) {
                    l.owner_next = head;
                }
                if head != NO_NODE {
                    if let Some(Some(h)) = self.nodes.get_mut(head as usize) {
                        h.owner_prev = last;
                    }
                }
                if let Some(h) = self.owners.get_mut(heir) {
                    h.first = gone.first;
                }
            }
            // (the nodes with spare grant go to the heir's list the same way)
            let (mut at, mut last) = (gone.spare_first, NO_NODE);
            while at != NO_NODE {
                self.step();
                let Some(Some(n)) = self.nodes.get(at as usize) else {
                    break;
                };
                last = at;
                at = n.spare_next;
            }
            if last != NO_NODE {
                let head = self.owners.get(heir).map_or(NO_NODE, |h| h.spare_first);
                if let Some(Some(l)) = self.nodes.get_mut(last as usize) {
                    l.spare_next = head;
                }
                if head != NO_NODE {
                    if let Some(Some(h)) = self.nodes.get_mut(head as usize) {
                        h.spare_prev = last;
                    }
                }
                if let Some(h) = self.owners.get_mut(heir) {
                    h.spare_first = gone.spare_first;
                }
            }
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

    /// The part of `meta_used` that is memory of this tree's own structures, which a doofs volume's count does not have (its lists and entries are on the
    /// disk): the two links of each node's owner list, and the entries of the user indexes. The differential against doofs compares the rest.
    pub fn structure_meta(&self) -> usize {
        (self.live - 1) * OWNER_LINK_BYTES + self.entry_meta // (the root costs nothing)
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
            Data::Socket { .. } => Kind::Socket,
        })
    }

    /// Size of a file or image extent in bytes (a directory has the number of its entries).
    pub fn size(&self, id: NodeId) -> Result<u64, Error> {
        Ok(node_size(self.node(id)?))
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
            owner_prev: NO_NODE,
            owner_next: NO_NODE,
            pinned: false,
            grant: 0,
            spare_prev: NO_NODE,
            hold_cost: 0,
            spare_next: NO_NODE,
            spared: false,
        };
        let id = if let Some(id) = self.free.pop() {
            self.nodes[id as usize] = Some(node);
            id
        } else {
            self.nodes.try_reserve(1).map_err(|_| Error::NoMemory)?;
            self.nodes.push(Some(node));
            (self.nodes.len() - 1) as NodeId
        };
        self.live += 1;
        self.meta += cost;
        let actor = self.actor;
        self.list_link(id, actor);
        self.name_in(id);
        self.sm_in(id);
        let now = self.now;
        self.sm_out(dir);
        let d = self.node_mut(dir)?;
        d.mtime = now;
        if let Data::Dir(m) = &mut d.data {
            m.insert(name.to_vec(), id);
        }
        self.sm_in(dir);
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
            Data::File { .. } | Data::Symlink(_) | Data::Socket { .. } => Err(Error::NotFound),
        }
    }

    /// Make the socket node `name` in `dir`, holding `handle` (the write end of the socket's channel), of type `ty`, with the permission bits `mode` (the `posix.mode` attribute, as `chmod`
    /// sets it). `tag`, if the server is to watch the owner's end of the channel, is what it names the node by (`socket_tag`). The account (the actor) pays for the node and its handle
    /// (`SOCKET_COST`). On an error nothing is made and the handle is still the caller's; on success the tree has it, and gives it back through `take_dead_handle` when the node goes.
    pub fn mksock(
        &mut self,
        dir: NodeId,
        name: &[u8],
        mode: u32,
        ty: u8,
        handle: u64,
        tag: Option<u64>,
    ) -> Result<NodeId, Error> {
        if !self.actor_room(SOCKET_COST) || !self.owner_room(self.actor, SOCKET_COST) {
            return Err(Error::Quota);
        }
        // (room for the handle of every live socket node, this one too, to wait to be taken: the removal of a node must not fail)
        self.dead
            .try_reserve(self.sockets + 1)
            .map_err(|_| Error::NoMemory)?;
        let id = self.insert(dir, name, Data::Socket { ty, handle, tag }, 0)?;
        let owner = self.actor;
        // (the node is the handle's until the mode is set: an attribute that cannot be had takes the node out again, without giving the handle back to the queue)
        if let Err(e) = self.attr_set(
            id,
            proto::file::ATTR_POSIX_MODE,
            AttrType::U64,
            &u64::from(mode).to_le_bytes(),
        ) {
            if let Ok(Node {
                data: Data::Socket { handle: h, .. },
                ..
            }) = self.node_mut(id)
            {
                *h = NO_HANDLE;
            }
            let _ = self.unlink(dir, name);
            return Err(e);
        }
        self.sockets += 1;
        self.owner_charge(owner, SOCKET_COST);
        self.node_mut(id)?.hold_cost = SOCKET_COST;
        Ok(id)
    }

    /// Take the socket node `id` out of its directory (its owner has gone, or the making of it was not finished), as an `unlink` does. `unmake_sock` also gives its handle back to the
    /// caller, who still has it: nothing is queued to be closed.
    pub fn remove_socket(&mut self, id: NodeId) -> Result<(), Error> {
        let n = self.node(id)?;
        if !matches!(n.data, Data::Socket { .. }) {
            return Err(Error::Invalid);
        }
        let (parent, name) = (n.parent, n.name.clone());
        self.unlink(parent, &name)
    }

    /// [`Fs::remove_socket`] for a node whose handle the caller keeps (the server could not finish making it): the handle is not queued to be closed.
    pub fn unmake_sock(&mut self, id: NodeId) -> Result<(), Error> {
        let was = match &mut self.node_mut(id)?.data {
            Data::Socket { handle, .. } => Some(core::mem::replace(handle, NO_HANDLE)),
            _ => None,
        };
        let r = self.remove_socket(id);
        if r.is_err() {
            // (the node is still there: it keeps its handle, and the count that goes with it)
            if let (Some(h), Ok(n)) = (was, self.node_mut(id)) {
                if let Data::Socket { handle, .. } = &mut n.data {
                    *handle = h;
                }
            }
        }
        r
    }

    /// The type and handle of the socket node `id` (`Invalid` for a node that is not one, `IsDirectory` for a directory).
    pub fn socket_of(&self, id: NodeId) -> Result<(u8, u64), Error> {
        match &self.node(id)?.data {
            Data::Socket { ty, handle, .. } => Ok((*ty, *handle)),
            Data::Dir(_) => Err(Error::IsDirectory),
            _ => Err(Error::Invalid),
        }
    }

    /// The tag a socket node was made with, if it was made to be watched.
    pub fn socket_tag(&self, id: NodeId) -> Option<u64> {
        match &self.nodes.get(id as usize)?.as_ref()?.data {
            Data::Socket { tag, .. } => *tag,
            _ => None,
        }
    }

    /// A handle of a socket node that has gone (unlinked, replaced by a rename, or freed with its directory), for the server to close; one at a time, `None` when there are no more.
    pub fn take_dead_handle(&mut self) -> Option<u64> {
        self.dead.pop()
    }

    /// How many socket nodes are live.
    pub fn socket_count(&self) -> usize {
        self.sockets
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
        self.sm_out(dir);
        let d = self.node_mut(dir)?;
        d.mtime = now;
        if let Data::Dir(m) = &mut d.data {
            m.remove(name);
        }
        self.sm_in(dir);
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
        // (the built-in index entries of what changes: the two directories' sizes and times, and the moved node's name)
        self.sm_out(from_dir);
        self.sm_out(to_dir);
        self.name_out(src);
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
        self.name_in(src);
        self.sm_in(from_dir);
        self.sm_in(to_dir);
        Ok(())
    }

    /// `rename` that does not replace (`RENAME_NOREPLACE`, the file protocol's `EXCLUSIVE` on `RENAME`): the same checks, and `Exists` when the target name is
    /// taken, by anything, the source itself included. Nothing is moved or freed then.
    pub fn rename_noreplace(
        &mut self,
        from_dir: NodeId,
        from_name: &[u8],
        to_dir: NodeId,
        to_name: &[u8],
    ) -> Result<(), Error> {
        check_name(from_name)?;
        check_name(to_name)?;
        self.lookup(from_dir, from_name)?;
        match self.lookup(to_dir, to_name) {
            Ok(_) => return Err(Error::Exists),
            Err(Error::NotFound) => {}
            Err(e) => return Err(e),
        }
        self.rename(from_dir, from_name, to_dir, to_name)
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
                self.list_unlink(n.owner, n.owner_prev, n.owner_next);
                if n.spared {
                    self.spare_unlink(n.owner, n.spare_prev, n.spare_next);
                }
                self.entry_meta -= self.index_remove(id, &n);
                self.meta -= n.cost + n.attr_cost;
                match n.data {
                    Data::File { len, file } => {
                        let e = eff(len, n.grant);
                        self.owner_credit(n.owner, held_of(e, n.pinned) + n.hold_cost);
                        self.bytes -= e;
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
                    Data::Socket { handle, .. } => {
                        // (what the account paid for the node's handle comes back, and the handle goes to the server to close: the room for it was made with the node)
                        self.owner_credit(n.owner, n.hold_cost);
                        if handle != NO_HANDLE {
                            self.sockets = self.sockets.saturating_sub(1);
                            self.dead.push(handle);
                        }
                    }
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
                .ok_or(Error::NoMemory),
            Data::Dir(_) => Err(Error::IsDirectory),
            Data::Image { .. } => Err(Error::ReadOnly),
            Data::Symlink(_) | Data::Socket { .. } => Err(Error::Invalid),
        }
    }

    /// Write `data` at `offset`, growing the file (a gap is zero-filled and counts against the
    /// quota). Nothing changes on error. Returns the bytes written.
    pub fn write(&mut self, id: NodeId, offset: u64, data: &[u8]) -> Result<usize, Error> {
        // (the node's built-in index entries, its size and time, are taken out before the change and put back after it, whatever it came to)
        self.sm_out(id);
        let r = self.write_inner(id, offset, data);
        self.sm_in(id);
        r
    }

    fn write_inner(&mut self, id: NodeId, offset: u64, data: &[u8]) -> Result<usize, Error> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::BadRange)?;
        let n = self.node(id)?;
        let old_len = match &n.data {
            Data::Dir(_) => return Err(Error::IsDirectory),
            Data::Image { .. } => return Err(Error::ReadOnly),
            Data::Symlink(_) | Data::Socket { .. } => return Err(Error::Invalid),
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
        self.sm_out(id);
        let r = self.set_size_inner(id, size);
        self.sm_in(id);
        r
    }

    fn set_size_inner(&mut self, id: NodeId, size: u64) -> Result<(), Error> {
        let n = self.node(id)?;
        match &n.data {
            Data::Dir(_) => return Err(Error::IsDirectory),
            Data::Image { .. } => return Err(Error::ReadOnly),
            Data::Symlink(_) | Data::Socket { .. } => return Err(Error::Invalid),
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

    /// Shorten the file to `size` (at most its length): the store first (it may refuse for want of memory), then the counts.
    fn shrink_to(&mut self, id: NodeId, size: usize) -> Result<(), Error> {
        let Some(Some(node)) = self.nodes.get_mut(id as usize) else {
            return Err(Error::NotFound);
        };
        let (owner, pinned, grant) = (node.owner, node.pinned, node.grant);
        let Data::File { len, file } = &mut node.data else {
            return Err(Error::IsDirectory);
        };
        let cur = *len;
        if size >= cur {
            return Ok(());
        }
        self.store.resize(file, cur, size).map_err(store_error)?;
        *len = size;
        let (was, now) = (eff(cur, grant), eff(size, grant));
        self.bytes -= was - now;
        self.owner_credit(owner, held_of(was, pinned) - held_of(now, pinned));
        self.spare_sync(id);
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
        // (what was granted to the writers is paid for already: a length inside it costs nothing more)
        let (pinned, grant) = (self.node(id)?.pinned, self.node(id)?.grant);
        let (was, now) = (eff(cur, grant), eff(new_len, grant));
        if self.bytes + (now - was) > self.limits.max_bytes {
            return Err(Error::Quota);
        }
        // the owner of the file pays, and so does every owner above it: for the whole chunks the file holds (T294), not its length
        let grow = held_of(now, pinned) - held_of(was, pinned);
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
        self.bytes += now - was;
        self.owner_charge(owner, grow);
        self.spare_sync(id);
        Ok(())
    }

    /// What the writers of file `id` may grow it to without asking (STR9), in bytes: 0 for none.
    pub fn grant_of(&self, id: NodeId) -> usize {
        self.node(id).map_or(0, |n| n.grant)
    }

    /// The file's length has changed under the tree, through a stream: `len` is what the file's object says now (its content size). The length is what the
    /// tree reports, and what a charge is made on is still `max(len, grant)`; a length past the grant (it cannot be, the kernel's limit is the grant or less)
    /// is charged without a check, since the bytes are there. A file that is not a regular file, or has an unreadable size, is left as it is.
    pub fn observe(&mut self, id: NodeId, new_len: usize) {
        let Some(Some(n)) = self.nodes.get(id as usize) else {
            return;
        };
        let (owner, pinned, grant) = (n.owner, n.pinned, n.grant);
        let cur = match &n.data {
            Data::File { len, .. } => *len,
            _ => return,
        };
        if cur == new_len {
            return;
        }
        self.sm_out(id);
        let (was, now) = (eff(cur, grant), eff(new_len, grant));
        if now > was {
            self.bytes += now - was;
            self.owner_charge(owner, held_of(now, pinned) - held_of(was, pinned));
        } else {
            self.bytes -= was - now;
            self.owner_credit(owner, held_of(was, pinned) - held_of(now, pinned));
        }
        if let Some(Some(Node {
            data: Data::File { len, .. },
            ..
        })) = self.nodes.get_mut(id as usize)
        {
            *len = new_len;
        }
        self.sm_in(id);
        self.spare_sync(id);
    }

    /// Set the file's modification time (what a stream's writes did, as the VMO's topic says).
    pub fn set_mtime(&mut self, id: NodeId, mtime: u64) {
        self.sm_out(id);
        if let Ok(n) = self.node_mut(id) {
            n.mtime = mtime;
        }
        self.sm_in(id);
    }

    /// The writers of file `id` ask for the file to be allowed to reach `offset + length` bytes (a GRANT request, STR9). The checks are those a write of
    /// that length made (in this order: the largest file, the half of memory `max_bytes` counts, the owner's account and those above it), for the end the
    /// request needs rounded up to a chunk, or more: the grant steps up by `max(16 KiB, 1 MiB at most, the size so far)`, so a file written bit by bit asks the
    /// server few times. If the step does not fit the end the request needs is tried, then that end rounded to a page. The answer is the new limit in
    /// bytes (a multiple of a page); `TooBig` and `Quota` are what the write would have said, and nothing changed.
    pub fn grant(&mut self, id: NodeId, offset: u64, length: u64) -> Result<usize, Error> {
        const STEP_MAX: usize = 1 << 20;
        let node = self.node(id)?;
        let (owner, pinned, grant) = (node.owner, node.pinned, node.grant);
        let len = match &node.data {
            Data::File { len, .. } => *len,
            Data::Dir(_) => return Err(Error::IsDirectory),
            _ => return Err(Error::Invalid),
        };
        if node.readonly {
            return Err(Error::ReadOnly);
        }
        let end = offset.checked_add(length).ok_or(Error::TooBig)?;
        let end = usize::try_from(end).map_err(|_| Error::TooBig)?;
        if end > self.limits.max_file {
            return Err(Error::TooBig);
        }
        let base = eff(len, grant);
        let page = |n: usize| n.div_ceil(store::PAGE) * store::PAGE;
        if page(end) <= base {
            // (inside what is charged already: the limit is brought up to it, free)
            let to = grant.max(page(end));
            if let Ok(n) = self.node_mut(id) {
                n.grant = to;
            }
            self.spare_sync(id);
            return Ok(to);
        }
        let max_file = self.limits.max_file;
        let asked = held(end).min(max_file);
        let step = base.next_power_of_two().clamp(CHUNK, STEP_MAX);
        let want = asked.max(held(base).saturating_add(step)).min(max_file);
        let mut refusal = Error::Quota;
        for cand in [want, asked, page(end)] {
            let cand = page(cand.max(end));
            if cand <= base {
                continue;
            }
            if self.bytes + (cand - base) > self.limits.max_bytes {
                refusal = Error::Quota;
                continue;
            }
            let grow = held_of(cand, pinned) - held_of(base, pinned);
            if !self.owner_room(owner, grow) {
                refusal = Error::Quota;
                continue;
            }
            self.bytes += cand - base;
            self.owner_charge(owner, grow);
            if let Ok(n) = self.node_mut(id) {
                n.grant = cand;
            }
            self.spare_sync(id);
            return Ok(cand);
        }
        // Not even the end asked for fits: grant what does, to a chunk (the largest multiple of 16 KiB the account, those above it and the machine's
        // half still have room for), if that is more than the file may already reach. The writer is served as far as it, asks again for the rest and is refused:
        // a quota is exact to a chunk, as the write it replaces was.
        let fits = |fs: &Self, cand: usize| {
            fs.bytes + cand.saturating_sub(base) <= fs.limits.max_bytes
                && fs.owner_room(owner, held_of(cand, pinned) - held_of(base, pinned))
        };
        let (mut lo, mut hi) = (held(base) / CHUNK, asked / CHUNK);
        // (`lo` chunks cost nothing more than what is charged; the search is for the largest count below `hi` that fits)
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if fits(self, mid * CHUNK) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let cand = lo * CHUNK;
        if cand > grant.max(offset as usize) && fits(self, cand) {
            self.bytes += cand.saturating_sub(base);
            self.owner_charge(owner, held_of(cand, pinned) - held_of(base, pinned));
            if let Ok(n) = self.node_mut(id) {
                n.grant = cand;
            }
            self.spare_sync(id);
            return Ok(cand);
        }
        Err(refusal)
    }

    /// Would `n` more bytes fit under the acting owner (the account of the connection making the request) and those above it? A request that makes the server
    /// spend for its client asks first, so an account with no room is refused whatever the file's owner has.
    pub fn actor_room(&self, n: usize) -> bool {
        self.actor == NO_OWNER || self.owner_room(self.actor, n)
    }

    /// Charge file `id`'s owner (and the accounts above it) `cost` bytes for the objects that hold the file outside the server, in place of what it was charged
    /// before (a figure that rises is refused with `Quota` if the account has no room, and nothing changes; one that falls is given back). The server sets it
    /// from the count of holders the kernel reports, at each open and when the last holder goes (0).
    pub fn set_hold_cost(&mut self, id: NodeId, cost: usize) -> Result<(), Error> {
        let n = self.node(id)?;
        let (owner, old) = (n.owner, n.hold_cost);
        if cost > old {
            // (the account of the request has room for the rise as well as the file's)
            if !self.owner_room(owner, cost - old) || !self.actor_room(cost - old) {
                return Err(Error::Quota);
            }
            self.owner_charge(owner, cost - old);
        } else {
            self.owner_credit(owner, old - cost);
        }
        self.node_mut(id)?.hold_cost = cost;
        Ok(())
    }

    /// Take the grant of file `id` down to `limit` bytes (what the kernel's limit is after a revoke: never below the content size rounded up to a page), and
    /// give the account what is no longer held back.
    pub fn set_grant(&mut self, id: NodeId, limit: usize) {
        let Some(Some(n)) = self.nodes.get(id as usize) else {
            return;
        };
        let (owner, pinned, grant) = (n.owner, n.pinned, n.grant);
        let len = match &n.data {
            Data::File { len, .. } => *len,
            _ => return,
        };
        if limit >= grant {
            return;
        }
        let (was, now) = (eff(len, grant), eff(len, limit));
        self.bytes -= was - now;
        self.owner_credit(owner, held_of(was, pinned) - held_of(now, pinned));
        if let Some(Some(n)) = self.nodes.get_mut(id as usize) {
            n.grant = limit;
        }
        self.spare_sync(id);
    }

    /// The first file, other than `id`, with spare grant on the list of `id`'s owner or of one above it: where a file that was refused for want of room may
    /// find some. `None` when there is none. The server revokes the file's spare (`pager_revoke`) and tells the tree what the kernel's limit is now (`set_grant`).
    pub fn spare_victim(&self, id: NodeId) -> Option<NodeId> {
        let mut cur = Some(self.node(id).ok()?.owner);
        while let Some(c) = cur {
            let o = self.ow(c)?;
            let mut at = o.spare_first;
            while at != NO_NODE {
                self.step();
                if at != id {
                    return Some(at);
                }
                at = match self.nodes.get(at as usize) {
                    Some(Some(n)) => n.spare_next,
                    _ => break,
                };
            }
            cur = o.parent;
        }
        None
    }

    /// The file's length as the tree knows it, and its grant: the bytes it is charged for are `max` of the two (the tests').
    pub fn file_extent(&self, id: NodeId) -> Option<(usize, usize)> {
        match self.nodes.get(id as usize)? {
            Some(Node {
                data: Data::File { len, .. },
                grant,
                ..
            }) => Some((*len, *grant)),
            _ => None,
        }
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
        let e = eff(len, node.grant);
        let grow = held_of(e, true) - held_of(e, pinned);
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

    /// Give `f` the store and the record and length of regular file `id` and let it make or find the store's object (STR9: a stream's VMO). Unlike
    /// [`Fs::share_file`] it charges nothing and pins nothing: the file's charge is what its length and its grant say.
    pub fn open_file<R>(
        &mut self,
        id: NodeId,
        f: impl FnOnce(&mut S, &mut S::File, usize) -> Result<R, StoreError>,
    ) -> Result<R, Error> {
        let Some(Some(node)) = self.nodes.get_mut(id as usize) else {
            return Err(Error::NotFound);
        };
        match &mut node.data {
            Data::File { len, file } => f(&mut self.store, file, *len).map_err(store_error),
            Data::Dir(_) => Err(Error::IsDirectory),
            _ => Err(Error::Invalid),
        }
    }

    /// The store's record of regular file `id`.
    pub fn file_record(&self, id: NodeId) -> Option<&S::File> {
        match self.nodes.get(id as usize)? {
            Some(Node {
                data: Data::File { file, .. },
                ..
            }) => Some(file),
            _ => None,
        }
    }

    /// The store's record of regular file `id`, to change (STR17: the lenders' counts).
    pub fn file_record_mut(&mut self, id: NodeId) -> Option<&mut S::File> {
        match self.nodes.get_mut(id as usize)? {
            Some(Node {
                data: Data::File { file, .. },
                ..
            }) => Some(file),
            _ => None,
        }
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

    /// The path of `id` relative to `below` (components joined by `/`), if `id` is strictly below it and linked. `left` is the call's remaining
    /// budget of steps: a walk that would spend more than it gives up (`OutOfBudget`), except when `first` (a call always finishes its first
    /// walk, so that it makes progress). Steps taken are subtracted and counted.
    fn path_below(&self, id: NodeId, below: NodeId, left: &mut usize, first: bool) -> Walk {
        let mut parts: Vec<Vec<u8>> = Vec::new();
        let mut at = id;
        while at != below {
            if !first && *left == 0 {
                return Walk::OutOfBudget;
            }
            *left = left.saturating_sub(1);
            self.step();
            let Ok(n) = self.node(at) else {
                return Walk::Outside;
            };
            if n.links == 0 || at == ROOT {
                return Walk::Outside;
            }
            let Some(name) = self.name_of(at) else {
                return Walk::Outside;
            };
            parts.push(name);
            at = n.parent;
        }
        if parts.is_empty() {
            return Walk::Outside;
        }
        parts.reverse();
        Walk::Below(parts.join(&b'/'))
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
        // (an attribute that an index covers costs its index entry as well: the entry is the node's memory too)
        let new_entry = self.entry_for(id, name, ty, value);
        let new_cost = name.len()
            + value.len()
            + ATTR_OVERHEAD
            + new_entry.as_ref().map_or(0, |k| entry_cost(k));
        let old_entry = n
            .attrs
            .get(name)
            .and_then(|(t, v)| self.entry_for(id, name, *t, v));
        let old_cost = n.attrs.get(name).map_or(0, |(_, v)| {
            name.len() + v.len() + ATTR_OVERHEAD + old_entry.as_ref().map_or(0, |k| entry_cost(k))
        });
        if new_cost > old_cost && self.meta + (new_cost - old_cost) > self.limits.max_meta {
            return Err(Error::Quota);
        }
        if let Some(k) = old_entry {
            self.entry_meta -= entry_cost(&k);
            if let Some(set) = self.index_sets.get_mut(name) {
                set.remove(&(k, id));
            }
        }
        if let Some(k) = new_entry {
            self.entry_meta += entry_cost(&k);
            if let Some(set) = self.index_sets.get_mut(name) {
                set.insert((k, id));
            }
        }
        self.attr_nodes.entry(name.to_vec()).or_default().insert(id);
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
        let (ty, v) = node.attrs.remove(name).ok_or(Error::NoAttr)?;
        if let Some(set) = self.attr_nodes.get_mut(name) {
            set.remove(&id);
            if set.is_empty() {
                self.attr_nodes.remove(name);
            }
        }
        let entry = self.entry_for(id, name, ty, &v);
        let mut cost = name.len() + v.len() + ATTR_OVERHEAD;
        if let Some(k) = entry {
            cost += entry_cost(&k);
            self.entry_meta -= entry_cost(&k);
            if let Some(set) = self.index_sets.get_mut(name) {
                set.remove(&(k, id));
            }
        }
        let node = self.node_mut(id)?;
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
        // the back-fill: every value of that type must be indexable, and its entries are charged. Only the nodes that have the attribute are visited
        // (`attr_nodes`), twice: the work follows the attributes of that name, not the nodes of the tree
        let ids: Vec<NodeId> = self
            .attr_nodes
            .get(name)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        let mut entries = 0usize;
        for &i in &ids {
            self.step();
            let Some((t, v)) = self.node(i).ok().and_then(|n| n.attrs.get(name)) else {
                continue;
            };
            if *t == ty {
                if v.len() > MAX_INDEX_VALUE {
                    return Err(Error::TooBig);
                }
                if i != ROOT {
                    // (a key is as long as its value: the numbers are 8 bytes either way)
                    entries += v.len() + 8 + INDEX_ENTRY_OVERHEAD;
                }
            }
        }
        let cost = name.len() + INDEX_OVERHEAD;
        if self.meta + cost + entries > self.limits.max_meta {
            return Err(Error::Quota);
        }
        let mut set = BTreeSet::new();
        for &i in &ids {
            self.step();
            if i == ROOT {
                continue;
            }
            let Some(Some(n)) = self.nodes.get_mut(i as usize) else {
                continue;
            };
            if let Some((t, v)) = n.attrs.get(name) {
                if *t == ty {
                    if let Ok(k) = ty.key(v) {
                        n.attr_cost += entry_cost(&k);
                        set.insert((k, i));
                    }
                }
            }
        }
        self.meta += cost + entries;
        self.entry_meta += entries;
        self.indexes.insert(name.to_vec(), ty);
        self.index_sets.insert(name.to_vec(), set);
        Ok(())
    }

    /// The user indexes (name, type) in bytewise order. The built-in ones are not listed.
    pub fn indexes(&self) -> Vec<(Vec<u8>, AttrType)> {
        self.indexes.iter().map(|(n, t)| (n.clone(), *t)).collect()
    }

    // ------------------------------------------------------------------------------------------------ the index sets (IOL7)

    /// The user-index entry that attribute `name` (of type `ty`, value `value`) of node `id` makes, if an index of that name and type exists and the
    /// node is not the root (which no query returns): its key.
    fn entry_for(&self, id: NodeId, name: &[u8], ty: AttrType, value: &[u8]) -> Option<Vec<u8>> {
        if id == ROOT || self.indexes.get(name) != Some(&ty) {
            return None;
        }
        ty.key(value).ok()
    }

    /// Put the node's `size` and `mtime` entries in the built-in sets.
    fn sm_in(&mut self, id: NodeId) {
        if id == ROOT {
            return;
        }
        if let Some(Some(n)) = self.nodes.get(id as usize) {
            self.size_set
                .insert((node_size(n).to_be_bytes().to_vec(), id));
            self.mtime_set.insert((n.mtime.to_be_bytes().to_vec(), id));
        }
    }

    /// Take them out again (before the size or the time changes).
    fn sm_out(&mut self, id: NodeId) {
        if id == ROOT {
            return;
        }
        if let Some(Some(n)) = self.nodes.get(id as usize) {
            self.size_set
                .remove(&(node_size(n).to_be_bytes().to_vec(), id));
            self.mtime_set.remove(&(n.mtime.to_be_bytes().to_vec(), id));
        }
    }

    fn name_in(&mut self, id: NodeId) {
        if id != ROOT {
            if let Some(Some(n)) = self.nodes.get(id as usize) {
                self.name_set.insert((n.name.clone(), id));
            }
        }
    }

    fn name_out(&mut self, id: NodeId) {
        if id != ROOT {
            if let Some(Some(n)) = self.nodes.get(id as usize) {
                self.name_set.remove(&(n.name.clone(), id));
            }
        }
    }

    /// A node that has been taken from `self.nodes` leaves every index: its name, size and time, and an entry for each attribute an index covers.
    /// Returns the bytes of its entries in the user indexes (they were part of its `attr_cost`).
    fn index_remove(&mut self, id: NodeId, n: &Node<S::File>) -> usize {
        let mut freed = 0;
        if id == ROOT {
            return freed;
        }
        self.name_set.remove(&(n.name.clone(), id));
        self.size_set
            .remove(&(node_size(n).to_be_bytes().to_vec(), id));
        self.mtime_set.remove(&(n.mtime.to_be_bytes().to_vec(), id));
        for name in n.attrs.keys() {
            if let Some(set) = self.attr_nodes.get_mut(name) {
                set.remove(&id);
                if set.is_empty() {
                    self.attr_nodes.remove(name);
                }
            }
        }
        for (name, (ty, v)) in &n.attrs {
            if self.indexes.get(name) == Some(ty) {
                if let (Ok(k), Some(set)) = (ty.key(v), self.index_sets.get_mut(name)) {
                    freed += entry_cost(&k);
                    set.remove(&(k, id));
                }
            }
        }
        freed
    }

    /// The type of an index and its set, for `query`.
    fn index_set(&self, index: &[u8]) -> Result<(AttrType, &BTreeSet<Entry>), Error> {
        Ok(if index == BUILTIN_NAME {
            (AttrType::Bytes, &self.name_set)
        } else if index == BUILTIN_SIZE {
            (AttrType::U64, &self.size_set)
        } else if index == BUILTIN_MTIME {
            (AttrType::U64, &self.mtime_set)
        } else {
            let ty = *self.indexes.get(index).ok_or(Error::NoIndex)?;
            (ty, self.index_sets.get(index).ok_or(Error::NoIndex)?)
        })
    }

    /// A term's values as keys of the index's type: `(lo, hi, eq)`.
    #[allow(clippy::type_complexity)]
    fn term_keys(
        ty: AttrType,
        term: &Term,
    ) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>), Error> {
        Ok(match term {
            Term::Eq(v) => (None, None, Some(ty.key(v)?)),
            Term::Range { lo, hi } => (
                lo.as_deref().map(|v| ty.key(v)).transpose()?,
                hi.as_deref().map(|v| ty.key(v)).transpose()?,
                None,
            ),
        })
    }

    /// The live, linked nodes strictly below `dir` whose key in `index` matches `term`, ordered by `(key, id)`, strictly after `after` when given, at
    /// most `min(max, MAX_QUERY)` of them (FS-SPEC 9.1): a range of the index's set, each entry's path checked on the way up. One call does at most
    /// [`QUERY_BUDGET`] steps (entries examined and parent steps; the first entry's walk is always finished): spent, it answers the hits so far with
    /// `more` and `resume`, the cursor to ask again `after`.
    pub fn query(
        &self,
        dir: NodeId,
        index: &[u8],
        term: &Term,
        after: Option<(&[u8], NodeId)>,
        max: usize,
    ) -> Result<QueryResult, Error> {
        use core::ops::Bound;
        if !matches!(self.node(dir)?.data, Data::Dir(_)) {
            return Err(Error::NotDirectory);
        }
        let (ty, set) = self.index_set(index)?;
        let (lo, hi, eq) = Self::term_keys(ty, term)?;
        // the first entry that can match, and the first that is past the term
        let mut start: Bound<Entry> = match (&eq, &lo) {
            (Some(k), _) | (None, Some(k)) => Bound::Included((k.clone(), 0)),
            (None, None) => Bound::Unbounded,
        };
        if let Some((ak, aid)) = after {
            let past = (ak.to_vec(), aid);
            let later = match &start {
                Bound::Included(s) => past >= *s,
                _ => true,
            };
            if later {
                start = Bound::Excluded(past);
            }
        }
        let in_term = |key: &[u8]| match (&eq, &hi) {
            (Some(e), _) => key == e.as_slice(),
            (None, Some(h)) => key < h.as_slice(),
            (None, None) => true,
        };
        let max = max.min(MAX_QUERY);
        let mut hits: Vec<Hit> = Vec::new();
        let (mut more, mut spent) = (false, false);
        let mut resume: Option<(Vec<u8>, NodeId)> = None;
        let mut left = QUERY_BUDGET;
        let mut examined = false;
        for (key, id) in set.range((start, Bound::Unbounded)) {
            if !in_term(key) {
                break;
            }
            if left == 0 {
                // the budget is spent: stop where the last examined entry was (it is in `resume`)
                more = true;
                spent = true;
                break;
            }
            left -= 1;
            self.step();
            if *id == dir {
                resume = Some((key.clone(), *id));
                examined = true;
                continue;
            }
            match self.path_below(*id, dir, &mut left, !examined) {
                Walk::OutOfBudget => {
                    // not examined: the cursor stays at the entry before it
                    more = true;
                    spent = true;
                    break;
                }
                Walk::Outside => {}
                Walk::Below(path) => {
                    if hits.len() == max {
                        more = true;
                        break;
                    }
                    hits.push(Hit {
                        id: *id,
                        key: key.clone(),
                        path,
                    });
                }
            }
            resume = Some((key.clone(), *id));
            examined = true;
        }
        // (`resume` is for the budget only: when `max` stopped the call, the last hit is the cursor)
        let resume = if spent { resume } else { None };
        Ok(QueryResult { hits, more, resume })
    }

    /// The independent reading of `query`: every node of the tree looked at (its key rebuilt from the node itself), no index set, no budget. Every
    /// match, ordered by `(key, id)`. The model tests check `query`, paged to the end, against it.
    #[cfg(any(test, feature = "model"))]
    pub fn query_by_scan(&self, dir: NodeId, index: &[u8], term: &Term) -> Result<Vec<Hit>, Error> {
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
        let (lo, hi, eq) = Self::term_keys(ty, term)?;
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
            if !hit {
                continue;
            }
            let mut left = usize::MAX;
            if let Walk::Below(_) = self.path_below(id, dir, &mut left, true) {
                found.push((key, id));
            }
        }
        found.sort();
        Ok(found
            .into_iter()
            .map(|(key, id)| {
                let mut left = usize::MAX;
                let path = match self.path_below(id, dir, &mut left, true) {
                    Walk::Below(p) => p,
                    _ => Vec::new(),
                };
                Hit { id, key, path }
            })
            .collect())
    }

    /// The index key of `id` for index `index`, if it has one.
    #[cfg(any(test, feature = "model"))]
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
        let Data::Dir(m) = &self.node(dir)?.data else {
            return Err(Error::NotDirectory);
        };
        // (a heap that cannot hold the page, or a name of it, is `NoMemory` and nothing is kept)
        let mut out: Vec<(Vec<u8>, Kind)> = Vec::new();
        out.try_reserve_exact(max.min(m.len()))
            .map_err(|_| Error::NoMemory)?;
        self.read_dir_visit(dir, after, max, |name, kind| {
            let mut copy = Vec::new();
            copy.try_reserve_exact(name.len())
                .map_err(|_| Error::NoMemory)?;
            copy.extend_from_slice(name);
            out.push((copy, kind)); // (room: reserved above)
            Ok(())
        })?;
        Ok(out)
    }

    /// [`Fs::read_dir`] without a copy: `visit` is given each entry's name (borrowed from the tree) and kind, in order, at most `max` of them; it allocates
    /// nothing, so a server answers a listing from a heap that has no room (the visitor's own storage is the caller's). An `Err` from `visit` ends the walk with it.
    pub fn read_dir_visit<'a>(
        &'a self,
        dir: NodeId,
        after: Option<&[u8]>,
        max: usize,
        mut visit: impl FnMut(&'a [u8], Kind) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.read_dir_visit_ids(dir, after, max, |name, kind, _| visit(name, kind))
    }

    /// [`Fs::read_dir_visit`] that also gives each entry's node.
    pub fn read_dir_visit_ids<'a>(
        &'a self,
        dir: NodeId,
        after: Option<&[u8]>,
        max: usize,
        mut visit: impl FnMut(&'a [u8], Kind, NodeId) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Data::Dir(m) = &self.node(dir)?.data else {
            return Err(Error::NotDirectory);
        };
        match after {
            Some(a) => {
                let range = m
                    .range::<[u8], _>((core::ops::Bound::Excluded(a), core::ops::Bound::Unbounded));
                for (name, id) in range.take(max) {
                    visit(name, self.kind(*id)?, *id)?;
                }
            }
            None => {
                for (name, id) in m.iter().take(max) {
                    visit(name, self.kind(*id)?, *id)?;
                }
            }
        }
        Ok(())
    }
}
