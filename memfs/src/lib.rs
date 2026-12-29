//! The memory filesystem's tree (S4-SPEC section 7), with no I/O: directories as ordered
//! maps, files whose bytes live in a `Store` (the heap's chunks, or a VMO per file, T16), boot-image files as read-only `(offset, length)` extents,
//! quota accounting, read-only subtrees, and reference counts so a node that is unlinked while
//! a connection has it open lives on until the last connection lets go. `no_std`,
//! `forbid(unsafe_code)`, host-tested against an independent path-keyed model.
//!
//! Step 0 of the disk filesystem (FS-SPEC section 9.1) adds, as the reference every other implementation must match:
//! a parent link and a modification time on every node, typed **attributes**, volume-wide **indexes** with back-fill,
//! **queries** filtered to a subtree, and **symlinks** that are never followed here.
//!
//! **Memory (FA6, OD422).** Nothing here allocates except through `falloc`, and a refused allocation is `Error::NoMemory` with the tree as it was: every
//! operation that changes the tree makes all the room its worst case needs before the first change. The paths that release (`release`, `unlink`,
//! `attr_remove`, `owner_release`) and the ones the server runs where it cannot refuse (`observe`, `set_mtime`) allocate nothing at all: the room they
//! need was kept by the operation that made the thing (the free list holds every node slot; the built-in indexes hold an entry for every live node).

#![no_std]
#![forbid(unsafe_code)]

mod attrs;
mod charge;
mod key;
mod store;

use attrs::Attrs;
use charge::{price, price_u64};
#[cfg(any(test, feature = "model"))]
use core::cell::Cell;
use core::ops::Bound;
use falloc::{FMap, FSet, FVec, NoMemory, Reserved};
use key::{Entry, Probe};

pub use key::IndexKey;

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
    slots: FVec<OwnerSlot>,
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
            slots: FVec::new(),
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
        self.slots.try_push(OwnerSlot {
            gen: 0,
            state: Ok(o),
        })?;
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
    /// flipped (so signed order is bytewise order), `Bytes` and `Text` as they are. The key borrows the value or holds its eight bytes: nothing is allocated.
    pub fn key(self, value: &[u8]) -> Result<IndexKey<'_>, Error> {
        match self {
            AttrType::Bytes => Ok(IndexKey::Bytes(value)),
            AttrType::Text => core::str::from_utf8(value)
                .map(|_| IndexKey::Bytes(value))
                .map_err(|_| Error::BadValue),
            AttrType::U64 => {
                let b: [u8; 8] = value.try_into().map_err(|_| Error::BadValue)?;
                Ok(IndexKey::Num(u64::from_le_bytes(b).to_be_bytes()))
            }
            AttrType::I64 => {
                let b: [u8; 8] = value.try_into().map_err(|_| Error::BadValue)?;
                Ok(IndexKey::Num(
                    (i64::from_le_bytes(b) as u64 ^ (1 << 63)).to_be_bytes(),
                ))
            }
        }
    }
}

/// A query's term on an index key (FS-SPEC 9.1): equality, or a range with the lower bound inclusive and the upper
/// bound exclusive, either optional. The values are given as raw attribute values of the index's type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Term<'a> {
    Eq(&'a [u8]),
    Range {
        lo: Option<&'a [u8]>,
        hi: Option<&'a [u8]>,
    },
}

/// One query result: the node, its key, and its path relative to the directory queried.
#[derive(Debug, PartialEq, Eq)]
pub struct Hit {
    pub id: NodeId,
    pub key: FVec<u8>,
    pub path: FVec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct QueryResult {
    pub hits: FVec<Hit>,
    /// There were more matches than `max`, or the call's work budget ran out.
    pub more: bool,
    /// Set only when the budget stopped the call: the `(key, id)` of the last index entry examined, to ask again `after`. (When `max` stopped it,
    /// the last hit is the cursor.)
    pub resume: Option<(FVec<u8>, NodeId)>,
}

/// A user index or the names: an entry for each node, in `(key, id)` order.
type Names = FMap<Entry<FVec<u8>>, ()>;
/// The sizes and the modification times: their keys are eight bytes, so an entry is made without allocating.
type Numbers = FMap<Entry<[u8; 8]>, ()>;

/// How one parent walk of a query ended.
enum Walk {
    /// The node is not below the directory (or is unlinked).
    Outside,
    /// The call's budget ran out before the walk ended.
    OutOfBudget,
    /// The path relative to the directory.
    Below(FVec<u8>),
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
    Dir(FMap<FVec<u8>, NodeId>),
    Image {
        offset: u64,
        len: u64,
    },
    Symlink(FVec<u8>),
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
    name: FVec<u8>,
    /// Wall-clock time of the last content change (FS-SPEC 9.1).
    mtime: u64,
    /// Attributes: name to (type, value).
    attrs: Attrs,
    /// Bytes of attributes charged to `max_meta`.
    attr_cost: usize,
    /// The heap the node holds beside its slot, as last counted into `Fs::items` (`recount`).
    held: usize,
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
    nodes: FVec<Option<Node<S::File>>>,
    /// The slots of `nodes` that are empty. Its capacity is at least `nodes.len()`, so freeing a node never allocates.
    free: FVec<NodeId>,
    live: usize,
    bytes: usize,
    meta: usize,
    /// The wall clock the server last gave (`set_time`).
    now: u64,
    /// User indexes: attribute name to type.
    indexes: FMap<FVec<u8>, AttrType>,
    /// The owners of file bytes, the root owner (the pool) among them.
    owners: OwnerTable,
    /// The built-in indexes, `(key, node)` of every node but the root: the node's name, its size and its modification time (the last two
    /// as 8 bytes, big-endian), and the user indexes, by attribute name. `query` is a range of one of them.
    /// (The three are kept with room for an entry of every live node, so that their entries can be taken out and put back with no allocation.)
    name_set: Names,
    size_set: Numbers,
    mtime_set: Numbers,
    index_sets: FMap<FVec<u8>, Index>,
    /// Bytes of `meta` that are the user-index entries (`entry_cost`): memory of this tree's own structures.
    entry_meta: usize,
    /// The nodes that have an attribute of each name: a `make_index` visits those and no others.
    attr_nodes: FMap<FVec<u8>, Holders>,
    /// The heap held by the nodes (`Node::held`), by the holders of each attribute name and by each index's set and keys: what
    /// the collections of this tree hold is added to it as it is read (`held_bytes`).
    items: usize,
    /// Work counted for the tests of the step bounds: nodes visited by `owner_release`, entries and parent steps visited by `query`.
    #[cfg(any(test, feature = "model"))]
    steps: Cell<u64>,
    /// The owner new nodes are made for (`set_actor`).
    actor: OwnerId,
    /// How many socket nodes are live, and the handles of those that are gone, not yet taken (`take_dead_handle`). The vector's room is made when a socket node is,
    /// for every live one, so that a node's removal never needs memory.
    sockets: usize,
    dead: FVec<u64>,
    /// Directories that were to be freed with entries in them: it cannot happen (a dying directory is empty), and if it does they are kept, not walked.
    leaked: u64,
}

/// The nodes that have an attribute of one name, and the heap this and its name hold.
struct Holders {
    set: FSet<NodeId>,
    held: usize,
}

/// One user index: its set, the heap its keys hold, and the heap all of it and its name hold.
struct Index {
    set: Names,
    keys: usize,
    held: usize,
}

/// What a new node's first attribute needs, made before the node is.
struct Initial {
    attrs: Attrs,
    cost: usize,
    entry_cost: usize,
    sets: AttrSets,
    name: &'static [u8],
}

/// The room, and the parts, that putting one attribute into the volume's structures (`attr_nodes`, its index) needs.
struct AttrSets {
    /// The entry of `attr_nodes` for a name no node had: the key and the set, with room for the node.
    holder: Option<(FVec<u8>, FSet<NodeId>)>,
    /// The key of the index entry, when an index covers the attribute.
    entry: Option<FVec<u8>>,
}

/// What an index entry of `key` costs: the key, the node's id and the set's own overhead.
fn entry_cost(key: &[u8]) -> usize {
    key.len() + 8 + INDEX_ENTRY_OVERHEAD
}

/// The set an index is kept in.
enum IndexSet<'a> {
    Names(&'a Names),
    Numbers(&'a Numbers),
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

fn copy(b: &[u8]) -> Result<FVec<u8>, NoMemory> {
    FVec::try_from_slice(b)
}

impl From<NoMemory> for Error {
    fn from(_: NoMemory) -> Error {
        Error::NoMemory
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
    /// An empty tree (`NoMemory` if even the root cannot be had).
    pub fn new(limits: Limits) -> Result<Fs, NoMemory> {
        Fs::with_store(limits, ChunkStore)
    }
}

impl<S: Store> Fs<S> {
    pub fn with_store(limits: Limits, store: S) -> Result<Fs<S>, NoMemory> {
        let root = Node {
            data: Data::Dir(FMap::new()),
            links: 1,
            refs: 0,
            readonly: false,
            cost: 0,
            parent: ROOT,
            name: FVec::new(),
            mtime: 0,
            attrs: Attrs::new(),
            attr_cost: 0,
            held: 0,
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
        owners
            .insert(Owner {
                parent: None,
                limit: usize::MAX,
                used: 0,
                conns: 1,
                kids: 0,
                first: ROOT,
                spare_first: NO_NODE,
            })
            .map_err(|_| NoMemory)?;
        let mut nodes = FVec::try_with_capacity(1)?;
        nodes.try_push(Some(root))?;
        let mut free = FVec::new();
        free.try_reserve(1)?;
        Ok(Fs {
            limits,
            store,
            nodes,
            free,
            live: 1,
            bytes: 0,
            meta: 0,
            now: 0,
            indexes: FMap::new(),
            owners,
            name_set: FMap::new(),
            size_set: FMap::new(),
            mtime_set: FMap::new(),
            index_sets: FMap::new(),
            entry_meta: 0,
            attr_nodes: FMap::new(),
            items: 0,
            #[cfg(any(test, feature = "model"))]
            steps: Cell::new(0),
            actor: ROOT_OWNER,
            sockets: 0,
            dead: FVec::new(),
            leaked: 0,
        })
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
        // (an owner is made for a connection, which the accounts bound: the table is counted, not refused here)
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

    /// What `max_meta` limits: the bytes of names, nodes, attributes and index entries, and never less than the heap this tree holds
    /// for them (`held_bytes`: its vectors and collections with their spare room, and every name, value and key).
    pub fn meta_used(&self) -> usize {
        self.meta.max(self.held_bytes())
    }

    /// The part of `meta_used` that a doofs volume keeps too: names, nodes, attributes and index entries, as counted (not the heap).
    pub fn meta_counted(&self) -> usize {
        self.meta
    }

    /// The part of `meta_used` that is memory of this tree's own structures, which a doofs volume's count does not have (its lists and
    /// entries are on the disk). The differential against doofs compares the rest.
    pub fn structure_meta(&self) -> usize {
        // (beside the two links of each node's owner list and the entries of the user indexes, which `meta` counts for the node and
        // its attributes, the heap beyond the count)
        self.meta_used() - self.meta + (self.live - 1) * OWNER_LINK_BYTES + self.entry_meta
    }

    /// The heap the tree holds for everything but the files' data. The work is bounded: every part is kept counted.
    pub fn held_bytes(&self) -> usize {
        let p = price_u64;
        let collections = self.name_set.heap_bytes_with(p)
            + self.size_set.heap_bytes_with(p)
            + self.mtime_set.heap_bytes_with(p)
            + self.indexes.heap_bytes_with(p)
            + self.index_sets.heap_bytes_with(p)
            + self.attr_nodes.heap_bytes_with(p);
        self.items
            + usize::try_from(collections).unwrap_or(usize::MAX)
            + price(self.nodes.capacity() * core::mem::size_of::<Option<Node<S::File>>>())
            + price(self.free.capacity() * core::mem::size_of::<NodeId>())
            + price(self.dead.capacity() * core::mem::size_of::<u64>())
            + price(self.owners.slots.capacity() * core::mem::size_of::<OwnerSlot>())
    }

    /// May the tree grow by about `growth` bytes of heap?
    fn room(&self, growth: usize) -> Result<(), Error> {
        if growth > 0 && self.meta_used().saturating_add(growth) > self.limits.max_meta {
            return Err(Error::Quota);
        }
        Ok(())
    }

    /// What making a node named by `name` bytes adds to the heap, about: its three copies of the name, and the blocks the vectors
    /// and the built-in indexes are about to need.
    fn node_growth(&self, dir: NodeId, name: usize) -> usize {
        let mut g = 3 * price(name);
        if self.free.is_empty() && self.nodes.len() == self.nodes.capacity() {
            let slot = core::mem::size_of::<Option<Node<S::File>>>();
            let cap = self.nodes.capacity();
            g += price(2 * cap * slot) - price(cap * slot);
            g += price((cap + 1).max(2 * self.free.capacity()) * core::mem::size_of::<NodeId>());
        }
        if !self.name_set.fits(self.live + 1) {
            g += price(falloc::fmap::CHUNK * core::mem::size_of::<(Entry<FVec<u8>>, ())>())
                + 2 * price(falloc::fmap::CHUNK * core::mem::size_of::<(Entry<[u8; 8]>, ())>());
        }
        g + self.dir_growth(dir)
    }

    /// What one more entry in directory `dir` adds, about.
    fn dir_growth(&self, dir: NodeId) -> usize {
        match self.node(dir).map(|n| &n.data) {
            Ok(Data::Dir(m)) if !m.has_room(1) => {
                price(falloc::fmap::CHUNK * core::mem::size_of::<(FVec<u8>, NodeId)>())
            }
            _ => 0,
        }
    }

    /// What setting attribute `name` of `id` to `value` adds to the heap, about: the name and value, the node's vector, the
    /// holders of the name and the index entry.
    fn attr_growth(&self, id: NodeId, name: &[u8], ty: AttrType, value: &[u8]) -> usize {
        let Ok(n) = self.node(id) else {
            return 0;
        };
        let chunk = |entry: usize| price(falloc::fmap::CHUNK * entry);
        let holder = chunk(core::mem::size_of::<(NodeId, ())>());
        let old = n.attrs.get(name);
        let mut g = match old {
            Some((_, v)) => price(value.len()).saturating_sub(price(v.len())),
            None => price(name.len()) + price(value.len()) + n.attrs.growth(),
        };
        if old.is_none() {
            g += match self.attr_nodes.get(name) {
                Some(h) if h.set.has_room(1) => 0,
                Some(_) => holder,
                None => {
                    let map = if self.attr_nodes.has_room(1) {
                        0
                    } else {
                        chunk(core::mem::size_of::<(FVec<u8>, Holders)>())
                    };
                    price(name.len()) + holder + map
                }
            };
        }
        if let (Some(k), Some(x)) = (self.index_key(name, ty, value), self.index_sets.get(name)) {
            if id != ROOT {
                let was = old
                    .and_then(|(t, v)| self.index_key(name, *t, v))
                    .map(|k| price(k.len()));
                g += match was {
                    Some(was) => price(k.len()).saturating_sub(was),
                    None if x.set.has_room(1) => price(k.len()),
                    None => price(k.len()) + chunk(core::mem::size_of::<(Entry<FVec<u8>>, ())>()),
                };
            }
        }
        g
    }

    /// Count again what node `id` holds (after a change to its name, attributes, entries or target).
    fn recount(&mut self, id: NodeId) {
        if let Some(Some(n)) = self.nodes.get_mut(id as usize) {
            let data = match &n.data {
                Data::Dir(m) => usize::try_from(m.heap_bytes_with(price_u64)).unwrap_or(usize::MAX),
                Data::Symlink(t) => price(t.capacity()),
                _ => 0,
            };
            // (the name three times: the node's, its directory entry's key and the name index's key)
            let now = 3 * price(n.name.capacity()) + n.attrs.held() + data;
            self.items = self.items - n.held + now;
            n.held = now;
        }
    }

    /// Count again what the holders of attribute `name` and its index hold.
    fn recount_attr(&mut self, name: &[u8]) {
        if let Some(h) = self.attr_nodes.get_mut(name) {
            let set = usize::try_from(h.set.heap_bytes_with(price_u64)).unwrap_or(usize::MAX);
            let now = set + price(name.len());
            self.items = self.items - h.held + now;
            h.held = now;
        }
        if let Some(x) = self.index_sets.get_mut(name) {
            let set = usize::try_from(x.set.heap_bytes_with(price_u64)).unwrap_or(usize::MAX);
            // (the index's name is a key of two maps)
            let now = set + x.keys + 2 * price(name.len());
            self.items = self.items - x.held + now;
            x.held = now;
        }
    }

    /// Node `id` no longer holds attribute `name`.
    fn unhold(&mut self, name: &[u8], id: NodeId) {
        if let Some(h) = self.attr_nodes.get_mut(name) {
            h.set.remove(&id);
            if h.set.is_empty() {
                self.items -= h.held;
                self.attr_nodes.remove(name);
            } else {
                self.recount_attr(name);
            }
        }
    }

    /// Take the entry `(key, id)` out of the index of `name`, if it is there.
    fn index_discard(&mut self, name: &[u8], key: &[u8], id: NodeId) {
        if let Some(x) = self.index_sets.get_mut(name) {
            if x.set.remove(&(key, id) as &dyn Probe).is_some() {
                x.keys -= price(key.len());
            }
        }
        self.recount_attr(name);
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

    /// Room in the three built-in indexes for `entries` entries, kept: they are changed afterwards with no allocation.
    fn reserve_built_ins(&mut self, entries: usize) -> Result<(), NoMemory> {
        self.name_set.fit_for(entries)?;
        self.size_set.fit_for(entries)?;
        self.mtime_set.fit_for(entries)
    }

    fn dir_mut(&mut self, dir: NodeId) -> Result<&mut FMap<FVec<u8>, NodeId>, Error> {
        match &mut self.node_mut(dir)?.data {
            Data::Dir(m) => Ok(m),
            _ => Err(Error::NotDirectory),
        }
    }

    /// Make a node named `name` in `dir`. All the room is made first (the slot, its place on the free list, the name's two copies and the directory's
    /// entry, the built-in indexes, the first attribute's); then nothing can fail.
    fn insert(
        &mut self,
        dir: NodeId,
        name: &[u8],
        data: Data<S::File>,
        extra: usize,
        first: Option<Initial>,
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
        let attr_cost = first.as_ref().map_or(0, |a| a.cost);
        if self.live >= self.limits.max_nodes || self.meta + cost + attr_cost > self.limits.max_meta
        {
            return Err(Error::Quota);
        }
        // (`extra`: a symlink's target; the first attribute's count stands for its blocks)
        self.room(
            self.node_growth(dir, name.len()) + price(extra) + first.as_ref().map_or(0, |a| a.cost),
        )?;
        // (the room, all of it, before the first change)
        let (entry_name, node_name, set_name) = (copy(name)?, copy(name)?, copy(name)?);
        if self.free.is_empty() {
            self.nodes.try_reserve(1)?;
            // (a slot more means room on the free list for one more: a node's removal must not need memory)
            let all = self.nodes.len() + 1;
            self.free.try_reserve(all)?;
        }
        self.reserve_built_ins(self.live + 1)?;
        let reserved = self.dir_mut(dir)?.reserve(1);
        // (counted whether or not it was had: a reservation refused part way keeps what it made)
        self.recount(dir);
        reserved?;

        let (attrs, attr_entry, initial) = match first {
            Some(a) => (a.attrs, a.entry_cost, Some((a.name, a.sets))),
            None => (Attrs::new(), 0, None),
        };
        let node = Node {
            cost,
            data,
            links: 1,
            refs: 0,
            readonly: false,
            parent: dir,
            name: node_name,
            mtime: self.now,
            attrs,
            attr_cost,
            held: 0,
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
            self.nodes.try_push(Some(node)).reserved();
            (self.nodes.len() - 1) as NodeId
        };
        self.live += 1;
        self.meta += cost + attr_cost;
        self.entry_meta += attr_entry;
        let actor = self.actor;
        self.list_link(id, actor);
        self.name_in(id, set_name);
        self.sm_in(id);
        if let Some((name, sets)) = initial {
            self.attr_apply(id, name, sets);
        }
        let now = self.now;
        self.sm_out(dir);
        let d = self.node_mut(dir)?;
        d.mtime = now;
        if let Data::Dir(m) = &mut d.data {
            m.insert_reserved(entry_name, id).reserved();
        }
        self.sm_in(dir);
        self.recount(dir);
        self.recount(id);
        Ok(id)
    }

    pub fn create_file(&mut self, dir: NodeId, name: &[u8]) -> Result<NodeId, Error> {
        let file = self.store.new_file();
        self.insert(dir, name, Data::File { len: 0, file }, 0, None)
    }

    pub fn mkdir(&mut self, dir: NodeId, name: &[u8]) -> Result<NodeId, Error> {
        self.insert(dir, name, Data::Dir(FMap::new()), 0, None)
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
        self.insert(dir, name, Data::Image { offset, len }, 0, None)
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
        self.room(
            price((self.sockets + 1) * core::mem::size_of::<u64>())
                .saturating_sub(price(self.dead.capacity() * core::mem::size_of::<u64>())),
        )?;
        self.dead.try_reserve(self.sockets + 1)?;
        // (the mode is the node's first attribute, made with it: an attribute that cannot be had leaves no node)
        let first = self.initial_attr(
            proto::file::ATTR_POSIX_MODE,
            AttrType::U64,
            &u64::from(mode).to_le_bytes(),
        )?;
        let owner = self.actor;
        let id = self.insert(dir, name, Data::Socket { ty, handle, tag }, 0, Some(first))?;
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
        // (the name is read into the frame: removing a node allocates nothing; a name is at most `MAX_COMPONENT` bytes, checked when it was made)
        let (parent, len) = (n.parent, n.name.len());
        let mut name = [0u8; proto::file::MAX_COMPONENT];
        let Some(dst) = name.get_mut(..len) else {
            return Err(Error::BadName);
        };
        dst.copy_from_slice(&n.name);
        self.unlink(parent, &name[..len])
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
        self.recount(dir);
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
        // (a target freed at once gives back what it holds; its entry is the one the new name takes)
        let back = match dst {
            Some(d) if self.node(d)?.refs == 0 => self.node(d)?.held,
            _ => 0,
        };
        let room = match dst {
            Some(_) => 0,
            None => self.dir_growth(to_dir),
        };
        self.room(
            (3 * price(to_name.len()) + room).saturating_sub(3 * price(from_name.len()) + back),
        )?;
        // (the room, all of it, before the target is removed: the new name three times over and its place in the destination)
        let (entry_name, node_name, set_name) = (copy(to_name)?, copy(to_name)?, copy(to_name)?);
        let reserved = self.dir_mut(to_dir)?.reserve(1);
        self.recount(to_dir);
        reserved?;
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
            m.insert_reserved(entry_name, src).reserved();
        }
        self.meta = self.meta - old_cost + new_cost;
        let moved = self.node_mut(src)?;
        moved.cost = new_cost;
        moved.parent = to_dir;
        moved.name = node_name;
        self.name_in(src, set_name);
        self.sm_in(from_dir);
        self.sm_in(to_dir);
        self.recount(from_dir);
        self.recount(to_dir);
        self.recount(src);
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

    /// Free node `id` if nothing names or holds it. Allocates nothing: the slot goes on a free list that has room for every slot. A dying directory is
    /// empty (`unlink` and `rename` refuse a full one, and an unlinked directory takes no entries), so there is nothing to walk; one that were not is
    /// kept, counted (`leaked`), not freed.
    fn collect(&mut self, id: NodeId) {
        let Some(Some(n)) = self.nodes.get(id as usize) else {
            return;
        };
        if n.links != 0 || n.refs != 0 || id == ROOT {
            return;
        }
        if matches!(&n.data, Data::Dir(m) if !m.is_empty()) {
            debug_assert!(false, "a dying directory that is not empty");
            self.leaked = self.leaked.saturating_add(1);
            return;
        }
        let Some(n) = self.nodes.get_mut(id as usize).and_then(Option::take) else {
            return;
        };
        self.list_unlink(n.owner, n.owner_prev, n.owner_next);
        if n.spared {
            self.spare_unlink(n.owner, n.spare_prev, n.spare_next);
        }
        self.items -= n.held;
        self.entry_meta -= self.index_remove(id, &n);
        self.meta -= n.cost + n.attr_cost;
        match n.data {
            Data::File { len, file } => {
                let e = eff(len, n.grant);
                self.owner_credit(n.owner, held_of(e, n.pinned) + n.hold_cost);
                self.bytes -= e;
                self.store.discard(file, len);
            }
            Data::Dir(_) | Data::Image { .. } | Data::Symlink(_) => {}
            Data::Socket { handle, .. } => {
                // (what the account paid for the node's handle comes back, and the handle goes to the server to close: the room for it was made with the node)
                self.owner_credit(n.owner, n.hold_cost);
                self.sockets = self.sockets.saturating_sub(1);
                if handle != NO_HANDLE {
                    self.dead.try_push(handle).reserved();
                }
            }
        }
        self.free.try_push(id).reserved();
        self.live -= 1;
        // (the indexes keep room for the live nodes, not for the most there ever were)
        self.name_set.lower_for(self.live);
        self.size_set.lower_for(self.live);
        self.mtime_set.lower_for(self.live);
    }

    /// Directories found non-empty when they were to be freed (always 0: a test and the server's log read it).
    pub fn leaked(&self) -> u64 {
        self.leaked
    }

    /// Up to `len` bytes of a file at `offset` (fewer at the end; empty past it).
    pub fn read(&self, id: NodeId, offset: u64, len: usize) -> Result<FVec<u8>, Error> {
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
    fn name_of(&self, id: NodeId) -> Option<&[u8]> {
        if id == ROOT {
            return None;
        }
        let n = self.node(id).ok()?;
        (n.links != 0).then_some(&n.name[..])
    }

    /// The path of `id` relative to `below` (components joined by `/`), if `id` is strictly below it and linked. `left` is the call's remaining
    /// budget of steps: a walk that would spend more than it gives up (`OutOfBudget`), except when `first` (a call always finishes its first
    /// walk, so that it makes progress). Steps taken are subtracted and counted. `NoMemory` when the path cannot be held.
    fn path_below(
        &self,
        id: NodeId,
        below: NodeId,
        left: &mut usize,
        first: bool,
    ) -> Result<Walk, NoMemory> {
        // (the path is gathered backwards, each name's bytes reversed, and turned round at the end: one buffer, built root-last)
        let mut path: FVec<u8> = FVec::new();
        let mut at = id;
        while at != below {
            if !first && *left == 0 {
                return Ok(Walk::OutOfBudget);
            }
            *left = left.saturating_sub(1);
            self.step();
            let Ok(n) = self.node(at) else {
                return Ok(Walk::Outside);
            };
            if n.links == 0 || at == ROOT {
                return Ok(Walk::Outside);
            }
            let Some(name) = self.name_of(at) else {
                return Ok(Walk::Outside);
            };
            path.try_reserve(name.len() + 1)?;
            if !path.is_empty() {
                path.try_push(b'/').reserved();
            }
            path.try_extend(name.iter().rev().copied()).reserved();
            at = n.parent;
        }
        if path.is_empty() {
            return Ok(Walk::Outside);
        }
        path.reverse();
        Ok(Walk::Below(path))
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

    /// The room that putting attribute `name` (type `ty`, value `value`) into the volume's structures needs, for a node that does not have to exist
    /// yet (`root`: it is the root, which no index holds). Nothing observable changes.
    fn attr_reserve(
        &mut self,
        name: &[u8],
        ty: AttrType,
        value: &[u8],
        root: bool,
    ) -> Result<AttrSets, Error> {
        let holder = match self.attr_nodes.get_mut(name) {
            Some(h) => {
                let reserved = h.set.reserve(1);
                self.recount_attr(name);
                reserved?;
                None
            }
            None => {
                self.attr_nodes.reserve(1)?;
                let mut set = FSet::new();
                set.reserve(1)?;
                Some((copy(name)?, set))
            }
        };
        let entry = match self.index_key(name, ty, value) {
            Some(k) if !root => {
                let k = copy(&k)?;
                if let Some(x) = self.index_sets.get_mut(name) {
                    let reserved = x.set.reserve(1);
                    self.recount_attr(name);
                    reserved?;
                }
                Some(k)
            }
            _ => None,
        };
        Ok(AttrSets { holder, entry })
    }

    /// Put node `id` into the holders of `name` and its index entry into the index, in the room `attr_reserve` made.
    fn attr_apply(&mut self, id: NodeId, name: &[u8], sets: AttrSets) {
        if let Some((key, mut set)) = sets.holder {
            set.insert_reserved(id).map(drop).reserved();
            self.attr_nodes
                .insert_reserved(key, Holders { set, held: 0 })
                .map(drop)
                .reserved();
        } else if let Some(h) = self.attr_nodes.get_mut(name) {
            h.set.insert_reserved(id).map(drop).reserved();
        }
        if let Some(key) = sets.entry {
            if let Some(x) = self.index_sets.get_mut(name) {
                x.keys += price(key.capacity());
                x.set
                    .insert_reserved(Entry::new(key, id), ())
                    .map(drop)
                    .reserved();
            }
        }
        self.recount_attr(name);
    }

    /// The first attribute of a node about to be made: its own map, its cost and the volume's room.
    fn initial_attr(
        &mut self,
        name: &'static [u8],
        ty: AttrType,
        value: &[u8],
    ) -> Result<Initial, Error> {
        Self::check_attr_name(name)?;
        ty.key(value)?;
        let entry_cost = self
            .index_key(name, ty, value)
            .map_or(0, |k| entry_cost(&k));
        let cost = name.len() + value.len() + ATTR_OVERHEAD + entry_cost;
        let mut attrs = Attrs::new();
        attrs.reserve()?;
        attrs.insert_reserved(copy(name)?, (ty, copy(value)?));
        let sets = self.attr_reserve(name, ty, value, false)?;
        Ok(Initial {
            attrs,
            cost,
            entry_cost,
            sets,
            name,
        })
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
        let new_entry = match self.index_key(name, ty, value) {
            Some(k) if id != ROOT => entry_cost(&k),
            _ => 0,
        };
        let new_cost = name.len() + value.len() + ATTR_OVERHEAD + new_entry;
        let old = n.attrs.get(name);
        let old_entry = match old {
            Some((t, v)) if id != ROOT => self.index_key(name, *t, v).map_or(0, |k| entry_cost(&k)),
            _ => 0,
        };
        let old_cost = old.map_or(0, |(_, v)| name.len() + v.len() + ATTR_OVERHEAD + old_entry);
        if new_cost > old_cost && self.meta + (new_cost - old_cost) > self.limits.max_meta {
            return Err(Error::Quota);
        }
        self.room(self.attr_growth(id, name, ty, value))?;
        // (the room, all of it, before the first change)
        let had = old.is_some();
        let value_copy = copy(value)?;
        let name_copy = if had {
            None
        } else {
            let reserved = self.node_mut(id)?.attrs.reserve();
            self.recount(id);
            reserved?;
            Some(copy(name)?)
        };
        let sets = self.attr_reserve(name, ty, value, id == ROOT)?;
        self.entry_remove(id, name);
        self.entry_meta = self.entry_meta - old_entry + new_entry;
        self.attr_apply(id, name, sets);
        let node = self.node_mut(id)?;
        match name_copy {
            Some(key) => node.attrs.insert_reserved(key, (ty, value_copy)),
            None => node.attrs.replace(name, (ty, value_copy)),
        }
        node.attr_cost = node.attr_cost - old_cost + new_cost;
        self.meta = self.meta - old_cost + new_cost;
        self.recount(id);
        Ok(())
    }

    /// Take the index entry of node `id`'s present value of `name` out, if it has one (no allocation).
    fn entry_remove(&mut self, id: NodeId, name: &[u8]) {
        let Some(Some(n)) = self.nodes.get(id as usize) else {
            return;
        };
        let Some((ty, v)) = n.attrs.get(name) else {
            return;
        };
        if self.indexes.get(name) != Some(ty) || id == ROOT {
            return;
        }
        let Ok(k) = ty.key(v) else {
            return;
        };
        // (the value is in the node while its key is looked at: a key of a number is its own array, a text's is the value)
        if let Some(x) = self.index_sets.get_mut(name) {
            if x.set.remove(&(&k[..], id) as &dyn Probe).is_some() {
                x.keys -= price(k.len());
            }
        }
        self.recount_attr(name);
    }

    /// The type and value of attribute `name` of `id` (borrowed: nothing is allocated).
    pub fn attr_get(&self, id: NodeId, name: &[u8]) -> Result<(AttrType, &[u8]), Error> {
        Self::check_attr_name(name)?;
        self.node(id)?
            .attrs
            .get(name)
            .map(|(t, v)| (*t, &v[..]))
            .ok_or(Error::NoAttr)
    }

    pub fn attr_remove(&mut self, id: NodeId, name: &[u8]) -> Result<(), Error> {
        Self::check_attr_name(name)?;
        let n = self.node(id)?;
        if n.readonly || matches!(n.data, Data::Image { .. }) {
            return Err(Error::ReadOnly);
        }
        let Some((ty, v)) = n.attrs.get(name) else {
            return Err(Error::NoAttr);
        };
        let entry = match self.index_key(name, *ty, v) {
            Some(k) if id != ROOT => entry_cost(&k),
            _ => 0,
        };
        let cost = name.len() + v.len() + ATTR_OVERHEAD + entry;
        self.entry_remove(id, name);
        self.unhold(name, id);
        let node = self.node_mut(id)?;
        node.attrs.remove(name);
        node.attr_cost -= cost;
        self.meta -= cost;
        self.entry_meta -= entry;
        self.recount(id);
        Ok(())
    }

    /// The attribute names of `id` in bytewise order (borrowed: nothing is allocated).
    pub fn attr_list(&self, id: NodeId) -> Result<impl Iterator<Item = &[u8]>, Error> {
        Ok(self.node(id)?.attrs.iter().map(|(n, _)| n))
    }

    /// Create an index on attribute `name` of type `ty` and back-fill it. Nothing changes on error.
    pub fn make_index(&mut self, name: &[u8], ty: AttrType) -> Result<(), Error> {
        Self::check_attr_name(name)?;
        if self.indexes.contains_key(name) {
            return Err(Error::Exists);
        }
        // the back-fill: every value of that type must be indexable, and its entries are charged. Only the nodes that have the attribute are visited
        // (`attr_nodes`), twice: the work follows the attributes of that name, not the nodes of the tree
        let mut entries = 0usize;
        let (mut keys_held, mut count) = (0usize, 0usize);
        for &i in self
            .attr_nodes
            .get(name)
            .into_iter()
            .flat_map(|h| h.set.iter())
        {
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
                    keys_held += price(ty.key(v).map_or(0, |k| k.len()));
                    count += 1;
                }
            }
        }
        let cost = name.len() + INDEX_OVERHEAD;
        if self.meta + cost + entries > self.limits.max_meta {
            return Err(Error::Quota);
        }
        // (the heap: the keys, the set's chunks, which entries that arrive in no order leave half full, and the two maps' entries)
        let chunk = |entry: usize| price(falloc::fmap::CHUNK * entry);
        let chunks = (count.div_ceil(falloc::fmap::CHUNK / 2) + 1)
            * chunk(core::mem::size_of::<(Entry<FVec<u8>>, ())>());
        let mut maps = 2 * price(name.len());
        if !self.indexes.has_room(1) {
            maps += chunk(core::mem::size_of::<(FVec<u8>, AttrType)>());
        }
        if !self.index_sets.has_room(1) {
            maps += chunk(core::mem::size_of::<(FVec<u8>, Index)>());
        }
        self.room(keys_held + chunks + maps)?;
        // the new index is built aside, and the room for it in the two maps made, before anything changes
        let mut set: Names = FMap::new();
        for &i in self
            .attr_nodes
            .get(name)
            .into_iter()
            .flat_map(|h| h.set.iter())
        {
            self.step();
            if i == ROOT {
                continue;
            }
            let Some((t, v)) = self.node(i).ok().and_then(|n| n.attrs.get(name)) else {
                continue;
            };
            if *t == ty {
                if let Ok(k) = ty.key(v) {
                    set.try_insert(Entry::new(copy(&k)?, i), ())?;
                }
            }
        }
        let keys: usize = set.keys().map(|e| price(e.key().len())).sum();
        let (index_name, set_name) = (copy(name)?, copy(name)?);
        self.indexes.reserve(1)?;
        self.index_sets.reserve(1)?;
        for e in set.keys() {
            if let Some(Some(n)) = self.nodes.get_mut(e.id() as usize) {
                n.attr_cost += entry_cost(e.key());
            }
        }
        self.meta += cost + entries;
        self.entry_meta += entries;
        self.indexes
            .insert_reserved(index_name, ty)
            .map(drop)
            .reserved();
        self.index_sets
            .insert_reserved(set_name, Index { set, keys, held: 0 })
            .map(drop)
            .reserved();
        self.recount_attr(name);
        Ok(())
    }

    /// The user indexes (name, type) in bytewise order. The built-in ones are not listed.
    pub fn indexes(&self) -> impl Iterator<Item = (&[u8], AttrType)> {
        self.indexes.iter().map(|(n, t)| (&n[..], *t))
    }

    // ------------------------------------------------------------------------------------------------ the index sets (IOL7)

    /// The key of the user-index entry that a value `value` of type `ty` for attribute `name` makes, if an index of that name and type exists.
    fn index_key<'v>(&self, name: &[u8], ty: AttrType, value: &'v [u8]) -> Option<IndexKey<'v>> {
        if self.indexes.get(name) != Some(&ty) {
            return None;
        }
        ty.key(value).ok()
    }

    /// Put the node's `size` and `mtime` entries in the built-in sets (in the room `reserve_built_ins` keeps: no allocation).
    fn sm_in(&mut self, id: NodeId) {
        if id == ROOT {
            return;
        }
        if let Some(Some(n)) = self.nodes.get(id as usize) {
            self.size_set
                .insert_reserved(Entry::new(node_size(n).to_be_bytes(), id), ())
                .map(drop)
                .reserved();
            self.mtime_set
                .insert_reserved(Entry::new(n.mtime.to_be_bytes(), id), ())
                .map(drop)
                .reserved();
        }
    }

    /// Take them out again (before the size or the time changes).
    fn sm_out(&mut self, id: NodeId) {
        if id == ROOT {
            return;
        }
        if let Some(Some(n)) = self.nodes.get(id as usize) {
            let (size, mtime) = (node_size(n).to_be_bytes(), n.mtime.to_be_bytes());
            self.size_set.discard(&(&size[..], id) as &dyn Probe);
            self.mtime_set.discard(&(&mtime[..], id) as &dyn Probe);
        }
    }

    fn name_in(&mut self, id: NodeId, name: FVec<u8>) {
        if id != ROOT {
            self.name_set
                .insert_reserved(Entry::new(name, id), ())
                .map(drop)
                .reserved();
        }
    }

    fn name_out(&mut self, id: NodeId) {
        if id != ROOT {
            if let Some(Some(n)) = self.nodes.get(id as usize) {
                self.name_set.discard(&(&n.name[..], id) as &dyn Probe);
            }
        }
    }

    /// A node that has been taken from `self.nodes` leaves every index: its name, size and time, and an entry for each attribute an index covers.
    /// Returns the bytes of its entries in the user indexes (they were part of its `attr_cost`). Allocates nothing.
    fn index_remove(&mut self, id: NodeId, n: &Node<S::File>) -> usize {
        let mut freed = 0;
        if id == ROOT {
            return freed;
        }
        let (size, mtime) = (node_size(n).to_be_bytes(), n.mtime.to_be_bytes());
        self.name_set.discard(&(&n.name[..], id) as &dyn Probe);
        self.size_set.discard(&(&size[..], id) as &dyn Probe);
        self.mtime_set.discard(&(&mtime[..], id) as &dyn Probe);
        for (name, (ty, v)) in n.attrs.iter() {
            self.unhold(name, id);
            if self.indexes.get(name) == Some(ty) {
                if let Ok(k) = ty.key(v) {
                    freed += entry_cost(&k);
                    self.index_discard(name, &k, id);
                }
            }
        }
        freed
    }

    /// The type of an index and its set, for `query`.
    fn index_set(&self, index: &[u8]) -> Result<(AttrType, IndexSet<'_>), Error> {
        Ok(if index == BUILTIN_NAME {
            (AttrType::Bytes, IndexSet::Names(&self.name_set))
        } else if index == BUILTIN_SIZE {
            (AttrType::U64, IndexSet::Numbers(&self.size_set))
        } else if index == BUILTIN_MTIME {
            (AttrType::U64, IndexSet::Numbers(&self.mtime_set))
        } else {
            let ty = *self.indexes.get(index).ok_or(Error::NoIndex)?;
            (
                ty,
                IndexSet::Names(&self.index_sets.get(index).ok_or(Error::NoIndex)?.set),
            )
        })
    }

    /// A term's values as keys of the index's type: `(lo, hi, eq)`.
    #[allow(clippy::type_complexity)]
    fn term_keys<'a>(
        ty: AttrType,
        term: &Term<'a>,
    ) -> Result<
        (
            Option<IndexKey<'a>>,
            Option<IndexKey<'a>>,
            Option<IndexKey<'a>>,
        ),
        Error,
    > {
        Ok(match term {
            Term::Eq(v) => (None, None, Some(ty.key(v)?)),
            Term::Range { lo, hi } => (
                lo.map(|v| ty.key(v)).transpose()?,
                hi.map(|v| ty.key(v)).transpose()?,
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
        term: &Term<'_>,
        after: Option<(&[u8], NodeId)>,
        max: usize,
    ) -> Result<QueryResult, Error> {
        if !matches!(self.node(dir)?.data, Data::Dir(_)) {
            return Err(Error::NotDirectory);
        }
        let (ty, set) = self.index_set(index)?;
        match set {
            IndexSet::Names(set) => self.query_set(dir, ty, set, term, after, max),
            IndexSet::Numbers(set) => self.query_set(dir, ty, set, term, after, max),
        }
    }

    fn query_set<K: AsRef<[u8]> + 'static>(
        &self,
        dir: NodeId,
        ty: AttrType,
        set: &FMap<Entry<K>, ()>,
        term: &Term<'_>,
        after: Option<(&[u8], NodeId)>,
        max: usize,
    ) -> Result<QueryResult, Error> {
        let (lo, hi, eq) = Self::term_keys(ty, term)?;
        // the first entry that can match, and the first that is past the term
        let mut start: Bound<(&[u8], NodeId)> = match (&eq, &lo) {
            (Some(k), _) | (None, Some(k)) => Bound::Included((&k[..], 0)),
            (None, None) => Bound::Unbounded,
        };
        if let Some(past) = after {
            let later = match &start {
                Bound::Included(s) => past >= *s,
                _ => true,
            };
            if later {
                start = Bound::Excluded(past);
            }
        }
        let in_term = |key: &[u8]| match (&eq, &hi) {
            (Some(e), _) => key == &e[..],
            (None, Some(h)) => key < &h[..],
            (None, None) => true,
        };
        let max = max.min(MAX_QUERY);
        let mut hits: FVec<Hit> = FVec::new();
        let (mut more, mut spent) = (false, false);
        let mut resume: Option<(&[u8], NodeId)> = None;
        let mut left = QUERY_BUDGET;
        let mut examined = false;
        let probe: (&[u8], NodeId);
        let from: Bound<&dyn Probe> = match start {
            Bound::Included(s) => {
                probe = s;
                Bound::Included(&probe)
            }
            Bound::Excluded(s) => {
                probe = s;
                Bound::Excluded(&probe)
            }
            Bound::Unbounded => Bound::Unbounded,
        };
        for (entry, _) in set.range_from::<dyn Probe>(from) {
            let (key, id) = (entry.key(), entry.id());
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
            if id == dir {
                resume = Some((key, id));
                examined = true;
                continue;
            }
            match self.path_below(id, dir, &mut left, !examined)? {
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
                    hits.try_push(Hit {
                        id,
                        key: copy(key)?,
                        path,
                    })?;
                }
            }
            resume = Some((key, id));
            examined = true;
        }
        // (`resume` is for the budget only: when `max` stopped the call, the last hit is the cursor)
        let resume = match resume.filter(|_| spent) {
            Some((k, id)) => Some((copy(k)?, id)),
            None => None,
        };
        Ok(QueryResult { hits, more, resume })
    }

    /// The independent reading of `query`: every node of the tree looked at (its key rebuilt from the node itself), no index set, no budget. Every
    /// match, ordered by `(key, id)`. The model tests check `query`, paged to the end, against it.
    #[cfg(any(test, feature = "model"))]
    pub fn query_by_scan(
        &self,
        dir: NodeId,
        index: &[u8],
        term: &Term<'_>,
    ) -> Result<FVec<Hit>, Error> {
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
        let mut found: FVec<Hit> = FVec::new();
        for (i, slot) in self.nodes.iter().enumerate() {
            let id = i as NodeId;
            if slot.is_none() || id == ROOT || id == dir {
                continue;
            }
            let Some(key) = self.key_of(id, index, ty)? else {
                continue;
            };
            let hit = match (&eq, &lo, &hi) {
                (Some(e), _, _) => key[..] == e[..],
                (None, l, h) => {
                    l.as_ref().is_none_or(|l| key[..] >= l[..])
                        && h.as_ref().is_none_or(|h| key[..] < h[..])
                }
            };
            if !hit {
                continue;
            }
            let mut left = usize::MAX;
            if let Walk::Below(path) = self.path_below(id, dir, &mut left, true)? {
                found.try_push(Hit { id, key, path })?;
            }
        }
        found.sort_unstable_by(|a, b| (&a.key, a.id).cmp(&(&b.key, b.id)));
        Ok(found)
    }

    /// The index key of `id` for index `index`, if it has one.
    #[cfg(any(test, feature = "model"))]
    fn key_of(&self, id: NodeId, index: &[u8], ty: AttrType) -> Result<Option<FVec<u8>>, NoMemory> {
        let Ok(n) = self.node(id) else {
            return Ok(None);
        };
        if index == BUILTIN_NAME {
            return self.name_of(id).map(copy).transpose();
        }
        if index == BUILTIN_SIZE {
            return copy(&node_size(n).to_be_bytes()).map(Some);
        }
        if index == BUILTIN_MTIME {
            return copy(&n.mtime.to_be_bytes()).map(Some);
        }
        match n.attrs.get(index) {
            Some((t, v)) if *t == ty => match ty.key(v) {
                Ok(k) => copy(&k).map(Some),
                Err(_) => Ok(None),
            },
            _ => Ok(None),
        }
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
        self.insert(dir, name, Data::Symlink(copy(target)?), target.len(), None)
    }

    /// The target of a symlink.
    pub fn read_link(&self, id: NodeId) -> Result<&[u8], Error> {
        match &self.node(id)?.data {
            Data::Symlink(t) => Ok(t),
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
    ) -> Result<FVec<(FVec<u8>, Kind)>, Error> {
        let Data::Dir(m) = &self.node(dir)?.data else {
            return Err(Error::NotDirectory);
        };
        // (a heap that cannot hold the page, or a name of it, is `NoMemory` and nothing is kept)
        let mut out: FVec<(FVec<u8>, Kind)> = FVec::try_with_capacity(max.min(m.len()))?;
        self.read_dir_visit(dir, after, max, |name, kind| {
            out.try_push((copy(name)?, kind)).reserved(); // (room: reserved above)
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
                let range = m.range_from::<[u8]>(Bound::Excluded(a));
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
