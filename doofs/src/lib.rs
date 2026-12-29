//! The filesystem proper (FS-SPEC section 8, step 3): the operations of `memfs` (create, mkdir, unlink, rename, read, write,
//! truncate, symlinks, directory listing, open-but-unlinked nodes, quotas) on an `fsfmt` volume. `memfs` is the oracle: the
//! error for every case is the same, and the differential test runs one operation sequence through both.
//!
//! Key space (all keys sort bytewise; integers are big-endian so ids and block numbers sort numerically):
//!
//! * `01 id` inode: kind, flags, links, parent, mtime, size, cost.
//! * `02 dir name` directory entry: the child's id.
//! * `03 id block` extent: the pointer of one 4 KiB block of file data (a hole has no entry and reads as zeros).
//! * `04 id part` symlink target, in parts (format 2): part 0, 1, ... each exactly `PART` bytes but the last.
//! * `05 id` orphan record: unlinked but still open; a mount reaps them (nothing is open after a mount).
//! * `06` counters: live nodes, bytes of file data, bytes of bookkeeping (the quota state).
//! * `07` the next node id (ids are never reused).
//! * `08 id name` an attribute: type byte and the first `PART` bytes of the value; `0c id name 00 part` the rest of a longer one
//!   (parts 1, 2, 3); `09 name` an index definition (type, number: u32); `0a number:u32 key id` an index entry; `0b id` a name;
//!   `0d` the next index number (u32, never reused).
//!
//! Every operation is a transaction: if it fails part way (the device is full or broken) the tree root, the pool and the
//! counters go back to where they were, so a later commit never records half an operation.
//!
//! Memory (FA7): every allocation can be refused, and a refusal is `Fs(Error::NoMemory)` with the volume as it was. Undoing a transaction and
//! letting go of a node allocate nothing. The walks of a range (`truncate`, the reaping of a node, listings, queries, an index's back-fill)
//! hold the nodes of one path and no more.

#![no_std]
#![forbid(unsafe_code)]

pub use attrs::{AttrType, Hit, HitSink, QueryEnd, QueryResult, Term};
use falloc::{FMap, FVec, NoMemory};
use fsfmt::node::Ptr;
use fsfmt::pool::{Pool, PoolError};
use fsfmt::tree::TreeError;
use fsfmt::volume::{VolError, Volume};
use fsfmt::{Device, Tree, BLOCK, KEY_EXTENT, MAX_KEY};
pub use memfs::{Error, Kind, Limits};

pub mod attrs;
pub mod bcache;
pub mod cache;
pub mod fsck;
pub mod grants;
pub mod unmade;

pub type NodeId = u64;
pub const ROOT: NodeId = 0;

/// What a node costs against `max_meta` beyond its name (the same number as `memfs`).
const NODE_OVERHEAD: usize = 96;

/// Blocks kept back from ordinary writes so that unlink, shrink and release still work on a full volume.
pub const RESERVE: u64 = 64;

/// The keys a writeback run changes besides its extents: the inode, the built-in size and mtime index keys of it (two removed and two put) and the counters.
pub const RUN_OTHER_KEYS: u64 = 6;

/// The most pages one promise covers, and one writeback transaction writes (the ticket's run: at most 64 pages, so that a server yields between runs).
pub const MAX_RUN_PAGES: u64 = 64;

/// What writing back `pages` pages in **one transaction** costs in a tree `depth` levels deep that the transaction may deepen by `growth` levels: the data blocks and the metadata
/// (`fsfmt::tree::meta_blocks` at `depth + growth`). A promise is priced with `TXN_GROWTH_LEVELS + SIT_GROWTH_LEVELS` (the tree may deepen while it sits), and a transaction that runs is priced again
/// with `TXN_GROWTH_LEVELS` at the depth of then (STR10).
pub fn run_cost(pages: u64, depth: u64, growth: u64) -> u64 {
    pages.saturating_add(fsfmt::tree::meta_blocks(
        pages.saturating_add(RUN_OTHER_KEYS),
        depth.saturating_add(growth),
    ))
}

/// A promise of blocks for **one** writeback transaction of at most `pages` pages (`Fs::reserve_pages`). **It is spent by one transaction and never spread over several**: the metadata of a
/// transaction is a cost of the transaction, not of its pages (a run of one page costs several blocks beyond its data block, a run of 64 about three times as many as one), so a promise
/// priced for 64 pages in one run is not enough for 64 runs of one page, and the blocks an earlier transaction frees go to the free list, where an ordinary write may take them. The server's rule
/// (`work/STR10.md`): a grant is written back in one transaction for each promise, and what is left of the grant's range after it is revoked and promised again by its next request.
/// Not `Clone`: it is given back (`Fs::release_promise`) or spent (`Fs::write_runs`), once.
#[must_use = "a promise that is dropped keeps its blocks out of reach: give it back with Fs::release_promise"]
#[derive(Debug, PartialEq, Eq)]
pub struct Reservation {
    blocks: u64,
    pages: u64,
}

/// The blocks of promises that were dropped with blocks in them (see [`Reservation`]'s `Drop`): never non-zero in a server that works; a test asserts it.
static LEAKED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// How many blocks of promises were dropped, not released or spent, since the process began.
pub fn leaked_promise_blocks() -> u64 {
    LEAKED.load(core::sync::atomic::Ordering::Relaxed)
}

impl Drop for Reservation {
    /// A promise that is dropped with blocks in it keeps them out of reach until the volume is mounted again: a bug in the server. It is counted (`leaked_promise_blocks`, which the server prints at its
    /// end and the tests assert is 0; a panic here would abort a test that is already failing). Give it back with `Fs::release_promise`, spend it with `Fs::write_runs`, or, when its blocks were
    /// drawn from outside it on purpose (a test), [`Reservation::forget`] it.
    fn drop(&mut self) {
        if self.blocks != 0 {
            LEAKED.fetch_add(self.blocks, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl Reservation {
    /// Drop the promise without giving its blocks back (a test that drew them itself, or one that means to leak): the one deliberate way out besides `release_promise` and `write_runs`.
    pub fn forget(mut self) {
        self.blocks = 0;
    }
    /// The blocks the promise holds.
    pub fn blocks(&self) -> u64 {
        self.blocks
    }
    /// The pages it was priced for.
    pub fn pages(&self) -> u64 {
        self.pages
    }
}

/// The bytes of one record of a link target or an attribute value: a tree record stays half a node (OD410 (2)).
pub const PART: usize = 1024;

/// A volume's ceilings are its own space (OD410 (2)): no count of nodes, and data, one file and bookkeeping may each fill the volume
/// (metadata lives in the same blocks; the tree's `NoSpace` is the real bound).
pub fn limits_for_volume(blocks: u64) -> Limits {
    let bytes = (blocks.saturating_mul(BLOCK as u64)).min(usize::MAX as u64 / 2) as usize;
    Limits {
        max_nodes: usize::MAX,
        max_bytes: bytes,
        max_file: bytes,
        max_meta: bytes,
    }
}

const K_INODE: u8 = 1;
const K_DIRENT: u8 = 2;
/// `04 id part`: a link target in parts (format 2).
const K_SYMLINK: u8 = 4;
const K_ORPHAN: u8 = 5;
const K_COUNTERS: u8 = 6;
const K_NEXTID: u8 = 7;
/// `08 id name`: an attribute (type byte, value).
const K_ATTR: u8 = 8;
/// `09 name`: an index definition (type byte, index number: u32).
const K_IDXDEF: u8 = 9;
/// `0a number:u32 escaped-key id`: an index entry (empty value).
const K_INDEX: u8 = 10;
/// `0b id`: the node's name in its directory (empty for the root).
const K_NAMEOF: u8 = 11;
/// `0c id name 00 part`: the parts after the first of an attribute value (1, 2, 3).
const K_ATTRMORE: u8 = 12;
/// `0d`: the number the next index gets (u32, big-endian; a number is never reused).
const K_IDXNEXT: u8 = 13;

/// An error of the operation (`Fs`, the same as `memfs`'s), or of the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    Fs(Error),
    /// The volume is full.
    NoSpace,
    /// A block failed its check or the structure is wrong: the volume is damaged.
    Corrupt,
    /// The device failed.
    Io,
}

impl From<Error> for FsError {
    fn from(e: Error) -> FsError {
        FsError::Fs(e)
    }
}

impl From<NoMemory> for FsError {
    fn from(_: NoMemory) -> FsError {
        FsError::Fs(Error::NoMemory)
    }
}

impl From<PoolError> for FsError {
    fn from(e: PoolError) -> FsError {
        match e {
            PoolError::NoSpace => FsError::NoSpace,
            PoolError::Dev(_) => FsError::Io,
            PoolError::Node(_) | PoolError::Promise => FsError::Corrupt,
            PoolError::NoMemory => FsError::Fs(Error::NoMemory),
        }
    }
}

impl From<TreeError> for FsError {
    fn from(e: TreeError) -> FsError {
        match e {
            TreeError::Pool(p) => p.into(),
            _ => FsError::Corrupt,
        }
    }
}

impl From<VolError> for FsError {
    fn from(e: VolError) -> FsError {
        match e {
            VolError::Dev(_) => FsError::Io,
            VolError::Pool(p) => p.into(),
            VolError::Tree(t) => t.into(),
            VolError::NoMemory => FsError::Fs(Error::NoMemory),
            _ => FsError::Corrupt,
        }
    }
}

type R<T> = Result<T, FsError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// Live nodes, including unlinked ones that are still open (and the root).
    pub nodes: u64,
    /// Bytes of file data (file sizes, holes included).
    pub bytes: u64,
    /// Bytes of names and node bookkeeping.
    pub meta: u64,
}

#[derive(Debug, Clone, Copy)]
struct Inode {
    kind: Kind,
    readonly: bool,
    links: u8,
    parent: NodeId,
    mtime: u64,
    /// File: bytes. Directory: entries. Symlink: target length.
    size: u64,
    cost: u32,
    /// Bytes of attributes charged to the metadata quota (names, values and a fixed overhead each).
    attr_cost: u32,
}

fn kind_code(k: Kind) -> u8 {
    match k {
        Kind::File => 1,
        Kind::Dir => 2,
        Kind::Symlink => 4,
        Kind::Image => 3,
        // (a disk cannot hold a channel: no inode of this kind is ever made, and `decode` refuses the code, SKT6)
        Kind::Socket => 5,
    }
}

impl Inode {
    fn encode(&self) -> [u8; 40] {
        let mut b = [0u8; 40];
        b[0] = kind_code(self.kind);
        b[1] = self.readonly as u8;
        b[2] = self.links;
        b[8..16].copy_from_slice(&self.parent.to_be_bytes());
        b[16..24].copy_from_slice(&self.mtime.to_be_bytes());
        b[24..32].copy_from_slice(&self.size.to_be_bytes());
        b[32..36].copy_from_slice(&self.cost.to_be_bytes());
        b[36..40].copy_from_slice(&self.attr_cost.to_be_bytes());
        b
    }

    fn decode(b: &[u8]) -> R<Inode> {
        if b.len() != 40 {
            return Err(FsError::Corrupt);
        }
        let kind = match b[0] {
            1 => Kind::File,
            2 => Kind::Dir,
            4 => Kind::Symlink,
            _ => return Err(FsError::Corrupt),
        };
        let u = |r: core::ops::Range<usize>| u64::from_be_bytes(b[r].try_into().expect("8 bytes"));
        Ok(Inode {
            kind,
            readonly: b[1] != 0,
            links: b[2],
            parent: u(8..16),
            mtime: u(16..24),
            size: u(24..32),
            cost: u32::from_be_bytes(b[32..36].try_into().expect("4 bytes")),
            attr_cost: u32::from_be_bytes(b[36..40].try_into().expect("4 bytes")),
        })
    }
}

fn k_inode(id: NodeId) -> [u8; 9] {
    let mut k = [K_INODE; 9];
    k[1..].copy_from_slice(&id.to_be_bytes());
    k
}

fn k_dirent(dir: NodeId, name: &[u8]) -> Result<FVec<u8>, NoMemory> {
    let mut k = FVec::try_with_capacity(9 + name.len())?;
    k.try_push(K_DIRENT)?;
    k.try_extend_from_slice(&dir.to_be_bytes())?;
    k.try_extend_from_slice(name)?;
    Ok(k)
}

fn k_extent(id: NodeId, block: u64) -> [u8; 17] {
    let mut k = [KEY_EXTENT; 17];
    k[1..9].copy_from_slice(&id.to_be_bytes());
    k[9..].copy_from_slice(&block.to_be_bytes());
    k
}

fn k_id(tag: u8, id: NodeId) -> [u8; 9] {
    let mut k = [tag; 9];
    k[1..].copy_from_slice(&id.to_be_bytes());
    k
}

/// `a - b` for values read from disk: a result below zero means the volume is damaged, not that the code is wrong.
fn sub(a: u64, b: u64) -> R<u64> {
    a.checked_sub(b).ok_or(FsError::Corrupt)
}

/// The first key after every key that starts with `prefix`.
fn prefix_end(prefix: &[u8]) -> Result<FVec<u8>, NoMemory> {
    let mut end = FVec::try_from_slice(prefix)?;
    while let Some(last) = end.pop() {
        if last != 0xff {
            end.try_push(last + 1)?;
            break;
        }
    }
    Ok(end)
}

/// The most blocks a read asks the device for at once.
const READ_GROUP: usize = 32;

/// The inode of `id` in the tree rooted at `root` (for the walks that hold the root and the pool).
fn inode_at<D: Device>(pool: &mut Pool<D>, root: Option<Ptr>, id: NodeId) -> R<Inode> {
    match Tree::get_at(pool, root, &k_inode(id))? {
        Some(v) => Inode::decode(&v),
        None => Err(Error::NotFound.into()),
    }
}

fn u64_of(v: &[u8]) -> R<u64> {
    Ok(u64::from_be_bytes(
        v.try_into().map_err(|_| FsError::Corrupt)?,
    ))
}

pub struct Fs<D: Device> {
    pub vol: Volume<D>,
    limits: Limits,
    counters: Counters,
    /// Open connections per node (not on disk: a mount starts with none).
    refs: FMap<NodeId, u32>,
    now: u64,
    /// Steps of work the queries have done (index entries examined and parent-walk steps), for the tests of the budget.
    #[cfg(any(test, feature = "model"))]
    steps: u64,
}

fn check_name(n: &[u8]) -> Result<(), Error> {
    proto::file::valid_name(n).map_err(memfs::name_error)
}

impl<D: Device> Fs<D> {
    /// Open the filesystem on a mounted volume: make the root if the volume is new, and reap the orphans (nodes unlinked
    /// while open, which no connection holds any more).
    pub fn open(vol: Volume<D>, limits: Limits) -> R<Fs<D>> {
        let mut vol = vol;
        vol.pool.set_reserve(RESERVE);
        let mut fs = Fs {
            vol,
            limits,
            counters: Counters::default(),
            refs: FMap::new(),
            now: 0,
            #[cfg(any(test, feature = "model"))]
            steps: 0,
        };
        match fs.get(&[K_COUNTERS])? {
            Some(v) if v.len() == 24 => {
                fs.counters = Counters {
                    nodes: u64_of(&v[..8])?,
                    bytes: u64_of(&v[8..16])?,
                    meta: u64_of(&v[16..])?,
                };
            }
            Some(_) => return Err(FsError::Corrupt),
            None => {
                fs.txn(|fs| {
                    fs.put_inode(
                        ROOT,
                        &Inode {
                            kind: Kind::Dir,
                            readonly: false,
                            links: 1,
                            parent: ROOT,
                            mtime: 0,
                            size: 0,
                            cost: 0,
                            attr_cost: 0,
                        },
                    )?;
                    fs.counters.nodes = 1;
                    fs.put(&[K_NEXTID], &1u64.to_be_bytes())?;
                    fs.put(&[K_IDXNEXT], &attrs::FIRST_USER.to_be_bytes())?;
                    Ok(())
                })?;
            }
        }
        let (lo, hi) = ([K_ORPHAN], [K_ORPHAN + 1]);
        if fs.first(&lo, &hi)?.is_some() {
            fs.txn_reserve(|fs| {
                // (reaping a node removes its orphan record, so the first one left is the next)
                while let Some((k, _)) = fs.first(&lo, &hi)? {
                    let id = u64_of(&k[1..])?;
                    fs.reap(id)?;
                }
                Ok(())
            })?;
        }
        fs.vol.commit()?;
        Ok(fs)
    }

    /// The most steps a parent walk may take before it is a cycle: the live nodes, and never more than the volume could hold (a record
    /// of a node is at least 40 bytes), so a damaged counter cannot make a walk long.
    pub(crate) fn walk_bound(&self) -> u64 {
        let room = self.vol.pool.dev.blocks().saturating_mul(BLOCK as u64) / 40;
        self.counters.nodes.min(room)
    }

    pub fn counters(&self) -> Counters {
        self.counters
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Steps of work `query` has done so far (entries examined plus parent-walk steps): a test hook for the call's budget.
    #[cfg(any(test, feature = "model"))]
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Make everything so far durable.
    pub fn commit(&mut self) -> R<()> {
        Ok(self.vol.commit()?)
    }

    pub fn into_volume(self) -> Volume<D> {
        self.vol
    }

    /// The device under the volume.
    pub fn device_mut(&mut self) -> &mut D {
        &mut self.vol.pool.dev
    }

    pub fn set_time(&mut self, now: u64) {
        self.now = now;
    }

    // ---------------------------------------------------------------------------------------------------- plumbing

    fn get(&mut self, key: &[u8]) -> R<Option<FVec<u8>>> {
        Ok(self.vol.tree.get(&mut self.vol.pool, key)?)
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> R<()> {
        self.vol.tree.insert(&mut self.vol.pool, key, value)?;
        Ok(())
    }

    fn del(&mut self, key: &[u8]) -> R<()> {
        self.vol.tree.delete(&mut self.vol.pool, key)?;
        Ok(())
    }

    /// Delete a key a walk has just found: not finding it again is a damaged volume (and the walk would not end).
    fn del_found(&mut self, key: &[u8]) -> R<()> {
        match self.vol.tree.delete(&mut self.vol.pool, key)? {
            Some(_) => Ok(()),
            None => Err(FsError::Corrupt),
        }
    }

    /// The first entry with `lo <= key < hi`: one step of a walk that changes the tree as it goes.
    fn first(&mut self, lo: &[u8], hi: &[u8]) -> R<Option<(FVec<u8>, FVec<u8>)>> {
        let root = self.vol.tree.root();
        Ok(Tree::first_in(
            &mut self.vol.pool,
            root,
            Some(lo),
            Some(hi),
        )?)
    }

    /// Store `bytes` as records `prefix ++ [part]`, `PART` bytes each (the last may be shorter), numbered from `first`. Nothing for no
    /// bytes. A transaction's business: the caller has made room by deleting what was there.
    fn put_parts(&mut self, prefix: &[u8], first: u8, bytes: &[u8]) -> R<()> {
        let mut k = FVec::try_with_capacity(prefix.len() + 1)?;
        k.try_extend_from_slice(prefix)?;
        for (i, chunk) in bytes.chunks(PART).enumerate() {
            k.truncate(prefix.len());
            k.try_push(
                u8::try_from(i)
                    .ok()
                    .and_then(|i| first.checked_add(i))
                    .ok_or(FsError::Corrupt)?,
            )?;
            self.put(&k, chunk)?;
        }
        Ok(())
    }

    /// The records `prefix ++ [part]` concatenated, or `None` for no record. Parts are numbered from `first` with no gap and are
    /// `PART` bytes each but the last; anything else is a damaged volume.
    fn get_parts(&mut self, prefix: &[u8], first: u8) -> R<Option<FVec<u8>>> {
        let ents = self.part_records(prefix)?;
        if ents.is_empty() {
            return Ok(None);
        }
        let mut out = FVec::new();
        for (i, (k, v)) in ents.iter().enumerate() {
            let want = u8::try_from(i).ok().and_then(|i| first.checked_add(i));
            let whole =
                v.len() == PART || (i + 1 == ents.len() && !v.is_empty() && v.len() <= PART);
            if k.len() != prefix.len() + 1 || want != Some(k[prefix.len()]) || !whole {
                return Err(FsError::Corrupt);
            }
            out.try_extend_from_slice(v)?;
        }
        Ok(Some(out))
    }

    /// Delete every record `prefix ++ [part]`.
    fn del_parts(&mut self, prefix: &[u8]) -> R<()> {
        for (k, _) in &self.part_records(prefix)? {
            self.del(k)?;
        }
        Ok(())
    }

    /// The records whose keys start with `prefix`, in order (a link has at most four parts, an attribute three more).
    fn part_records(&mut self, prefix: &[u8]) -> R<fsfmt::tree::Entries> {
        // (a link has four parts at most and an attribute three more: a longer run is a damaged volume, and is not read whole)
        const MOST: usize = 8;
        let hi = prefix_end(prefix)?;
        let root = self.vol.tree.root();
        let ents = Tree::range_limited(&mut self.vol.pool, root, Some(prefix), Some(&hi), MOST)?;
        if ents.len() == MOST {
            return Err(FsError::Corrupt);
        }
        Ok(ents)
    }

    fn inode(&mut self, id: NodeId) -> Result<Inode, FsError> {
        match self.get(&k_inode(id))? {
            Some(v) => Inode::decode(&v),
            None => Err(Error::NotFound.into()),
        }
    }

    /// Store `n`; the built-in size and mtime index entries follow it (a node is in them while it is linked).
    fn put_inode(&mut self, id: NodeId, n: &Inode) -> R<()> {
        let old = match self.get(&k_inode(id))? {
            Some(v) => Some(Inode::decode(&v)?),
            None => None,
        };
        self.put(&k_inode(id), &n.encode())?;
        if id != ROOT {
            let want = attrs::builtin_keys(n);
            let had = old.as_ref().and_then(attrs::builtin_keys);
            for e in had.iter().flatten() {
                if !want.iter().flatten().any(|w| w == e) {
                    self.del(&attrs::k_index(e.0, &e.1, id)?)?;
                }
            }
            for e in want.iter().flatten() {
                if !had.iter().flatten().any(|h| h == e) {
                    self.put(&attrs::k_index(e.0, &e.1, id)?, b"")?;
                }
            }
        }
        Ok(())
    }

    /// Record `id`'s name (and, while it is linked, its entry in the built-in name index).
    fn set_name(&mut self, id: NodeId, name: &[u8]) -> R<()> {
        if let Some(old) = self.get(&k_id(K_NAMEOF, id))? {
            self.del(&attrs::k_index(attrs::IDX_NAME, &old, id)?)?;
        }
        self.put(&k_id(K_NAMEOF, id), name)?;
        self.put(&attrs::k_index(attrs::IDX_NAME, name, id)?, b"")
    }

    /// The node is no longer named: its name leaves the index (the record goes when the node does).
    fn unname(&mut self, id: NodeId) -> R<()> {
        if let Some(old) = self.get(&k_id(K_NAMEOF, id))? {
            self.del(&attrs::k_index(attrs::IDX_NAME, &old, id)?)?;
        }
        Ok(())
    }

    fn save_counters(&mut self) -> R<()> {
        let mut v = [0u8; 24];
        v[..8].copy_from_slice(&self.counters.nodes.to_be_bytes());
        v[8..16].copy_from_slice(&self.counters.bytes.to_be_bytes());
        v[16..].copy_from_slice(&self.counters.meta.to_be_bytes());
        self.put(&[K_COUNTERS], &v)
    }

    /// Run `f` as one transaction: on error the tree, the pool and the counters are as they were.
    fn txn<T>(&mut self, f: impl FnMut(&mut Self) -> R<T>) -> R<T> {
        self.txn_with(false, f)
    }

    /// A transaction on a deleting path: it may use the space kept in reserve.
    fn txn_reserve<T>(&mut self, f: impl FnMut(&mut Self) -> R<T>) -> R<T> {
        self.txn_with(true, f)
    }

    fn txn_with<T>(&mut self, reserve: bool, mut f: impl FnMut(&mut Self) -> R<T>) -> R<T> {
        let mut retried = false;
        loop {
            let root = self.vol.tree.root();
            let counters = self.counters;
            self.vol.pool.begin();
            self.vol.pool.allow_reserve(reserve);
            let r = f(self).and_then(|t| self.save_counters().map(|()| t));
            // (to keep the operation is a commit point: after a read that was not answered, which the operation may have gone
            // past, nothing is kept and it is run again; after it, running it again would do it twice)
            let r = r.and_then(|t| match self.vol.pool.dev.commit_point() {
                true => Ok(t),
                false => Err(FsError::Io),
            });
            self.vol.pool.allow_reserve(false);
            match r {
                Ok(t) => {
                    self.vol.pool.end();
                    return Ok(t);
                }
                Err(e) => {
                    self.vol.pool.rollback();
                    self.vol.tree = Tree::from_root(root);
                    self.counters = counters;
                    // Space freed by earlier operations comes back only when a commit makes the old root unneeded: commit
                    // and try once more before telling the caller the volume is full.
                    if e == FsError::NoSpace && !retried {
                        retried = true;
                        if self.vol.commit().is_ok() {
                            continue;
                        }
                    }
                    return Err(e);
                }
            }
        }
    }

    // ----------------------------------------------------------------------------------------------------- queries

    pub fn kind(&mut self, id: NodeId) -> R<Kind> {
        Ok(self.inode(id)?.kind)
    }

    /// Size of a file in bytes (a directory has the number of its entries, a symlink its target length).
    pub fn size(&mut self, id: NodeId) -> R<u64> {
        Ok(self.inode(id)?.size)
    }

    /// The names `id` has: 0 for an unlinked node that is still held.
    pub fn links(&mut self, id: NodeId) -> R<u8> {
        Ok(self.inode(id)?.links)
    }

    pub fn is_readonly(&mut self, id: NodeId) -> R<bool> {
        Ok(self.inode(id)?.readonly)
    }

    pub fn set_readonly(&mut self, id: NodeId) -> R<()> {
        self.txn(|fs| {
            let mut n = fs.inode(id)?;
            n.readonly = true;
            fs.put_inode(id, &n)
        })
    }

    pub fn parent(&mut self, id: NodeId) -> R<NodeId> {
        Ok(self.inode(id)?.parent)
    }

    pub fn mtime(&mut self, id: NodeId) -> R<u64> {
        Ok(self.inode(id)?.mtime)
    }

    pub fn lookup(&mut self, dir: NodeId, name: &[u8]) -> R<NodeId> {
        check_name(name)?;
        if self.inode(dir)?.kind != Kind::Dir {
            return Err(Error::NotDirectory.into());
        }
        match self.get(&k_dirent(dir, name)?)? {
            Some(v) => u64_of(&v),
            None => Err(Error::NotFound.into()),
        }
    }

    pub fn walk(&mut self, start: NodeId, components: &[&[u8]]) -> R<NodeId> {
        let mut at = start;
        for c in components {
            at = self.lookup(at, c)?;
        }
        Ok(at)
    }

    /// How many directories below `root` `dir` is (0 for `root` itself); `Invalid` if `dir` is not at or below it.
    pub fn depth_below(&mut self, dir: NodeId, root: NodeId) -> R<usize> {
        let mut at = dir;
        let mut depth = 0;
        while at != root {
            if at == ROOT {
                return Err(Error::Invalid.into());
            }
            at = self.inode(at)?.parent;
            depth += 1;
            if depth as u64 > self.walk_bound() {
                return Err(FsError::Corrupt); // more steps than live nodes: a parent cycle on a damaged volume
            }
        }
        Ok(depth)
    }

    /// Visit the entries of `dir` in bytewise name order, strictly after `after`, until `f` says no more. Each name is lent from the node it
    /// is in: nothing is collected (FA7).
    pub fn read_dir_visit(
        &mut self,
        dir: NodeId,
        after: Option<&[u8]>,
        f: &mut dyn FnMut(&[u8], Kind, NodeId) -> bool,
    ) -> R<()> {
        if self.inode(dir)?.kind != Kind::Dir {
            return Err(Error::NotDirectory.into());
        }
        let lo = match after {
            Some(a) => {
                let mut k = k_dirent(dir, a)?;
                k.try_push(0)?; // names have no NUL: this is the first key after `a`
                k
            }
            None => k_dirent(dir, b"")?,
        };
        let hi = k_dirent(dir.saturating_add(1), b"")?;
        let root = self.vol.tree.root();
        Tree::for_each_in::<D, FsError>(
            &mut self.vol.pool,
            root,
            Some(&lo),
            Some(&hi),
            &mut |pool, k, v| {
                let child = u64_of(v)?;
                let kind = inode_at(pool, root, child)?.kind;
                Ok(f(&k[9..], kind, child))
            },
        )
    }

    /// Entries of `dir` in bytewise name order, strictly after `after`, at most `max` of them.
    pub fn read_dir(
        &mut self,
        dir: NodeId,
        after: Option<&[u8]>,
        max: usize,
    ) -> R<FVec<(FVec<u8>, Kind)>> {
        let mut out = FVec::new();
        for (name, kind, _) in self.read_dir_ids(dir, after, max)? {
            out.try_push((name, kind))?;
        }
        Ok(out)
    }

    /// [`Fs::read_dir`], each entry with its node (the id `stat` says).
    pub fn read_dir_ids(
        &mut self,
        dir: NodeId,
        after: Option<&[u8]>,
        max: usize,
    ) -> R<FVec<(FVec<u8>, Kind, NodeId)>> {
        let mut out = FVec::new();
        let mut short = Ok(());
        self.read_dir_visit(dir, after, &mut |name, kind, child| {
            if out.len() >= max {
                return false;
            }
            short = FVec::try_from_slice(name)
                .and_then(|n| out.try_push((n, kind, child)).map_err(|_| NoMemory));
            short.is_ok() && out.len() < max
        })?;
        short?;
        Ok(out)
    }

    pub fn read_link(&mut self, id: NodeId) -> R<FVec<u8>> {
        match self.inode(id)?.kind {
            Kind::Symlink => {
                let n = self.inode(id)?;
                let t = self
                    .get_parts(&k_id(K_SYMLINK, id), 0)?
                    .ok_or(FsError::Corrupt)?;
                // (the target is the node's size, and a link target fits a message)
                if t.len() as u64 != n.size || t.len() > proto::file::MAX_LINK_TARGET {
                    return Err(FsError::Corrupt);
                }
                Ok(t)
            }
            Kind::Dir => Err(Error::IsDirectory.into()),
            _ => Err(Error::Invalid.into()),
        }
    }

    // ----------------------------------------------------------------------------------------------------- creation

    fn next_id(&mut self) -> R<NodeId> {
        let id = u64_of(&self.get(&[K_NEXTID])?.ok_or(FsError::Corrupt)?)?;
        self.put(
            &[K_NEXTID],
            &id.checked_add(1).ok_or(FsError::Corrupt)?.to_be_bytes(),
        )?;
        Ok(id)
    }

    fn insert(&mut self, dir: NodeId, name: &[u8], kind: Kind, target: Option<&[u8]>) -> R<NodeId> {
        let extra_cost = target.map_or(0, <[u8]>::len);
        check_name(name)?;
        let d = self.inode(dir)?;
        if d.kind != Kind::Dir {
            return Err(Error::NotDirectory.into());
        }
        if self.get(&k_dirent(dir, name)?)?.is_some() {
            return Err(Error::Exists.into());
        }
        if d.readonly {
            return Err(Error::ReadOnly.into());
        }
        // a directory unlinked while open takes no entries
        if d.links == 0 {
            return Err(Error::NotFound.into());
        }
        let cost = name.len() + NODE_OVERHEAD;
        if self.counters.nodes >= self.limits.max_nodes as u64
            || self.counters.meta + (cost + extra_cost) as u64 > self.limits.max_meta as u64
        {
            return Err(Error::Quota.into());
        }
        self.txn(|fs| {
            let id = fs.next_id()?;
            fs.put_inode(
                id,
                &Inode {
                    kind,
                    readonly: false,
                    links: 1,
                    parent: dir,
                    mtime: fs.now,
                    size: extra_cost as u64,
                    cost: (cost + extra_cost) as u32,
                    attr_cost: 0,
                },
            )?;
            fs.set_name(id, name)?;
            if let Some(t) = target {
                fs.put_parts(&k_id(K_SYMLINK, id), 0, t)?;
            }
            fs.put(&k_dirent(dir, name)?, &id.to_be_bytes())?;
            let mut d = d;
            d.mtime = fs.now;
            d.size += 1;
            fs.put_inode(dir, &d)?;
            fs.counters.nodes += 1;
            fs.counters.meta += (cost + extra_cost) as u64;
            Ok(id)
        })
    }

    pub fn create_file(&mut self, dir: NodeId, name: &[u8]) -> R<NodeId> {
        self.insert(dir, name, Kind::File, None)
    }

    pub fn mkdir(&mut self, dir: NodeId, name: &[u8]) -> R<NodeId> {
        self.insert(dir, name, Kind::Dir, None)
    }

    /// Create the symlink `name` in `dir`; the target may never climb above the connection root `root` (FS-SPEC 9.1).
    pub fn symlink(&mut self, dir: NodeId, name: &[u8], target: &[u8], root: NodeId) -> R<NodeId> {
        let depth = self.depth_below(dir, root)?;
        proto::file::check_link_target(target, depth).map_err(|_| Error::BadTarget)?;
        // one transaction: the node, its entry and its target are made together or not at all (review finding 4)
        self.insert(dir, name, Kind::Symlink, Some(target))
    }

    // ------------------------------------------------------------------------------------------------------ removal

    /// Remove `id`'s data, records and counters.
    fn reap(&mut self, id: NodeId) -> R<()> {
        let n = self.inode(id)?;
        match n.kind {
            Kind::File => {
                self.truncate_blocks(id, 0)?;
                self.counters.bytes = sub(self.counters.bytes, n.size)?;
            }
            Kind::Symlink => self.del_parts(&k_id(K_SYMLINK, id))?,
            _ => {}
        }
        self.drop_attrs(id)?;
        self.del(&k_inode(id))?;
        self.del(&k_id(K_ORPHAN, id))?;
        self.del(&k_id(K_NAMEOF, id))?;
        self.counters.nodes = sub(self.counters.nodes, 1)?;
        self.counters.meta = sub(self.counters.meta, n.cost as u64 + n.attr_cost as u64)?;
        Ok(())
    }

    /// The last name is gone: free the node now, or keep it as an orphan while a connection holds it.
    fn drop_link(&mut self, id: NodeId) -> R<()> {
        let mut n = self.inode(id)?;
        n.links = 0;
        self.unname(id)?;
        if self.refs.get(&id).copied().unwrap_or(0) > 0 {
            self.put_inode(id, &n)?;
            self.put(&k_id(K_ORPHAN, id), b"")
        } else {
            self.put_inode(id, &n)?;
            self.reap(id)
        }
    }

    pub fn unlink(&mut self, dir: NodeId, name: &[u8]) -> R<()> {
        check_name(name)?;
        let d = self.inode(dir)?;
        if d.readonly {
            return Err(Error::ReadOnly.into());
        }
        if d.kind != Kind::Dir {
            return Err(Error::NotDirectory.into());
        }
        let target = u64_of(&self.get(&k_dirent(dir, name)?)?.ok_or(Error::NotFound)?)?;
        let t = self.inode(target)?;
        if t.kind == Kind::Dir && t.size != 0 {
            return Err(Error::NotEmpty.into());
        }
        self.txn_reserve(|fs| {
            fs.del(&k_dirent(dir, name)?)?;
            let mut d = d;
            d.mtime = fs.now;
            d.size = sub(d.size, 1)?;
            fs.put_inode(dir, &d)?;
            fs.drop_link(target)
        })
    }

    /// `rename` that does not replace (`memfs::Fs::rename_noreplace`): `Exists` when the target name is taken, and nothing changes.
    pub fn rename_noreplace(
        &mut self,
        from_dir: NodeId,
        from_name: &[u8],
        to_dir: NodeId,
        to_name: &[u8],
    ) -> R<()> {
        check_name(from_name)?;
        check_name(to_name)?;
        self.lookup(from_dir, from_name)?;
        match self.lookup(to_dir, to_name) {
            Ok(_) => return Err(Error::Exists.into()),
            Err(FsError::Fs(Error::NotFound)) => {}
            Err(e) => return Err(e),
        }
        self.rename(from_dir, from_name, to_dir, to_name)
    }

    /// `rename(2)` as `memfs` has it: an existing target is replaced if both are files (or links), or both directories and
    /// the target is empty; the node is the same afterwards; a directory cannot move below itself.
    pub fn rename(
        &mut self,
        from_dir: NodeId,
        from_name: &[u8],
        to_dir: NodeId,
        to_name: &[u8],
    ) -> R<()> {
        check_name(from_name)?;
        check_name(to_name)?;
        let src = self.lookup(from_dir, from_name)?;
        for d in [from_dir, to_dir] {
            let n = self.inode(d)?;
            if n.kind != Kind::Dir {
                return Err(Error::NotDirectory.into());
            }
            if n.readonly {
                return Err(Error::ReadOnly.into());
            }
            if n.links == 0 {
                return Err(Error::NotFound.into());
            }
        }
        let dst = match self.lookup(to_dir, to_name) {
            Ok(id) => Some(id),
            Err(FsError::Fs(Error::NotFound)) => None,
            Err(e) => return Err(e),
        };
        if dst == Some(src) {
            return Ok(());
        }
        let s = self.inode(src)?;
        let src_is_dir = s.kind == Kind::Dir;
        if src_is_dir && self.is_within(src, to_dir)? {
            return Err(Error::Invalid.into());
        }
        let mut credit = 0u64;
        if let Some(d) = dst {
            let dn = self.inode(d)?;
            match (dn.kind == Kind::Dir, src_is_dir) {
                (true, true) if dn.size != 0 => return Err(Error::NotEmpty.into()),
                (true, false) => return Err(Error::IsDirectory.into()),
                (false, true) => return Err(Error::NotDirectory.into()),
                _ => {}
            }
            if self.refs.get(&d).copied().unwrap_or(0) == 0 {
                credit = dn.cost as u64;
            }
        }
        // a symlink's cost includes its target: a rename changes only the name part
        let target_len = if s.kind == Kind::Symlink {
            s.size as usize
        } else {
            0
        };
        let old_cost = s.cost as usize;
        let new_cost = to_name.len() + NODE_OVERHEAD + target_len;
        if new_cost > old_cost
            && self.counters.meta - credit + (new_cost - old_cost) as u64
                > self.limits.max_meta as u64
        {
            return Err(Error::Quota.into());
        }
        self.txn(|fs| {
            if let Some(d) = dst {
                fs.del(&k_dirent(to_dir, to_name)?)?;
                let mut t = fs.inode(to_dir)?;
                t.size = sub(t.size, 1)?;
                fs.put_inode(to_dir, &t)?;
                fs.drop_link(d)?;
            }
            fs.del(&k_dirent(from_dir, from_name)?)?;
            let mut f = fs.inode(from_dir)?;
            f.mtime = fs.now;
            f.size = sub(f.size, 1)?;
            fs.put_inode(from_dir, &f)?;
            fs.put(&k_dirent(to_dir, to_name)?, &src.to_be_bytes())?;
            let mut t = fs.inode(to_dir)?;
            t.mtime = fs.now;
            t.size += 1;
            fs.put_inode(to_dir, &t)?;
            fs.counters.meta = fs.counters.meta - old_cost as u64 + new_cost as u64;
            let mut m = fs.inode(src)?;
            m.cost = new_cost as u32;
            m.parent = to_dir;
            fs.put_inode(src, &m)?;
            fs.set_name(src, to_name)
        })
    }

    /// Is `target` the directory `root` itself or somewhere below it?
    fn is_within(&mut self, root: NodeId, target: NodeId) -> R<bool> {
        let mut at = target;
        for _ in 0..=self.walk_bound() {
            // (more steps than live nodes is a cycle, on any volume)
            if at == root {
                return Ok(true);
            }
            if at == ROOT {
                return Ok(false);
            }
            at = self.inode(at)?.parent;
        }
        Err(FsError::Corrupt)
    }

    /// A connection starts holding `id`. A refusal holds nothing.
    pub fn retain(&mut self, id: NodeId) -> R<()> {
        self.inode(id)?;
        match self.refs.get_mut(&id) {
            Some(n) => *n += 1,
            None => {
                self.refs.try_insert(id, 1)?;
            }
        }
        Ok(())
    }

    /// A connection lets go; an unlinked node nobody holds is freed. The hold is given up whatever the answer (that allocates nothing); an
    /// error says the node has **not** been freed, and [`Fs::reap_unheld`] tries again (a mount reaps it too).
    pub fn release(&mut self, id: NodeId) -> R<()> {
        if let Some(n) = self.refs.get_mut(&id) {
            *n -= 1;
            if *n == 0 {
                self.refs.remove(&id);
            }
        }
        self.reap_unheld(id)
    }

    /// Free `id` if it is unlinked and nobody holds it; `Ok` when there is nothing to do.
    pub fn reap_unheld(&mut self, id: NodeId) -> R<()> {
        if self.refs.contains_key(&id) || id == ROOT {
            return Ok(());
        }
        match self.inode(id) {
            Ok(n) if n.links == 0 => self.txn_reserve(|fs| fs.reap(id)),
            Ok(_) | Err(FsError::Fs(Error::NotFound)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    // ------------------------------------------------------------------------------------------------------ content

    /// Up to `len` bytes of a file at `offset` (fewer at the end; empty past it).
    pub fn read(&mut self, id: NodeId, offset: u64, len: usize) -> R<FVec<u8>> {
        let size = self.file_for_read(id)?;
        let start = offset.min(size);
        let end = start.saturating_add(len as u64).min(size);
        let mut out = FVec::new();
        out.try_resize((end - start) as usize, 0)?;
        self.read_into(id, offset, &mut out)?;
        Ok(out)
    }

    /// The size of a node whose bytes can be read.
    fn file_for_read(&mut self, id: NodeId) -> R<u64> {
        let n = self.inode(id)?;
        match n.kind {
            Kind::File => Ok(n.size),
            Kind::Dir => Err(Error::IsDirectory.into()),
            Kind::Image => Err(Error::ReadOnly.into()),
            Kind::Symlink | Kind::Socket => Err(Error::Invalid.into()),
        }
    }

    /// [`Fs::read`] into the caller's buffer: the bytes of the file from `offset`, as many as fit and there are. Returns how many.
    pub fn read_into(&mut self, id: NodeId, offset: u64, out: &mut [u8]) -> R<usize> {
        let size = self.file_for_read(id)?;
        let start = offset.min(size);
        let end = start.saturating_add(out.len() as u64).min(size);
        let (mut at, mut done) = (start, 0usize);
        while at < end {
            // the pointers first, then the data: a device with a cache is told the blocks of a group at once, and reads them together
            let first = at / BLOCK as u64;
            let n = (end.div_ceil(BLOCK as u64) - first).min(READ_GROUP as u64) as usize;
            let mut ptrs = [None::<Ptr>; READ_GROUP];
            let mut addrs = [0u64; READ_GROUP];
            let mut held = 0;
            for (i, slot) in ptrs.iter_mut().take(n).enumerate() {
                *slot = match self.get(&k_extent(id, first + i as u64))? {
                    Some(v) if v.len() == 32 => Some(Ptr::decode(&v)),
                    Some(_) => return Err(FsError::Corrupt),
                    None => None,
                };
                if let Some(p) = slot {
                    addrs[held] = p.addr;
                    held += 1;
                }
            }
            self.vol.pool.dev.prefetch(&addrs[..held]);
            for ptr in ptrs.iter().take(n) {
                let o = (at % BLOCK as u64) as usize;
                let take = (BLOCK - o).min((end - at) as usize);
                match ptr {
                    Some(ptr) => {
                        let blk = self.vol.pool.read_data(ptr)?;
                        out[done..done + take].copy_from_slice(&blk[o..o + take]);
                    }
                    None => out[done..done + take].fill(0),
                }
                at += take as u64;
                done += take;
            }
        }
        Ok(done)
    }

    /// Ask the device for up to `blocks` blocks of the file from block `from` on, ahead of the read that will want them (SIO3: a
    /// reader going through a file in order). Only a hint: nothing is read into the caller, and an error is not reported.
    pub fn read_ahead(&mut self, id: NodeId, from: u64, blocks: u64) {
        let root = self.vol.tree.root();
        let (lo, hi) = (
            k_extent(id, from),
            k_extent(id, from.saturating_add(blocks)),
        );
        let mut addrs = [0u64; READ_GROUP];
        let mut held = 0;
        let walked = Tree::for_each_in::<D, TreeError>(
            &mut self.vol.pool,
            root,
            Some(&lo),
            Some(&hi),
            &mut |pool, _, v| {
                if v.len() == 32 {
                    addrs[held] = Ptr::decode(v).addr;
                    held += 1;
                    if held == READ_GROUP {
                        pool.dev.prefetch(&addrs);
                        held = 0;
                    }
                }
                Ok(true)
            },
        );
        if walked.is_ok() {
            self.vol.pool.dev.prefetch(&addrs[..held]);
        }
    }

    fn file_for_write(&mut self, id: NodeId) -> R<Inode> {
        let n = self.inode(id)?;
        match n.kind {
            Kind::Dir => return Err(Error::IsDirectory.into()),
            Kind::Image => return Err(Error::ReadOnly.into()),
            Kind::Symlink | Kind::Socket => return Err(Error::Invalid.into()),
            Kind::File => {}
        }
        if n.readonly {
            return Err(Error::ReadOnly.into());
        }
        Ok(n)
    }

    /// Write `data` at `offset`, growing the file (a gap reads as zeros and counts against the quota). Nothing changes on
    /// error. Returns the bytes written.
    pub fn write(&mut self, id: NodeId, offset: u64, data: &[u8]) -> R<usize> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::BadRange)?;
        let n = self.file_for_write(id)?;
        if data.is_empty() {
            return Ok(0);
        }
        if end > self.limits.max_file as u64 {
            return Err(Error::TooBig.into());
        }
        let grow = end.saturating_sub(n.size);
        if self.counters.bytes + grow > self.limits.max_bytes as u64 {
            return Err(Error::Quota.into());
        }
        self.txn(|fs| {
            let mut at = offset;
            let mut rest = data;
            while !rest.is_empty() {
                let (b, o) = (at / BLOCK as u64, (at % BLOCK as u64) as usize);
                let take = (BLOCK - o).min(rest.len());
                fs.write_block(id, b, o, &rest[..take])?;
                at += take as u64;
                rest = &rest[take..];
            }
            let mut n = fs.inode(id)?;
            n.size = n.size.max(end);
            n.mtime = fs.now;
            fs.put_inode(id, &n)?;
            fs.counters.bytes += grow;
            Ok(data.len())
        })
    }

    /// Promise the blocks to write back at most `pages` pages (at most `MAX_RUN_PAGES`) in one transaction (`run_cost` at the tree's depth): `NoSpace` now, at the grant, or the blocks are promised
    /// and no ordinary write can take them (STR10). The tree's depth is read here (one read of the root, which the block cache holds).
    pub fn reserve_pages(&mut self, pages: u64) -> R<Reservation> {
        let depth = self.vol.tree.depth(&mut self.vol.pool)?;
        self.reserve_pages_at(pages, depth)
    }

    /// `reserve_pages` for a server that kept the tree's depth from an earlier look: **never below the tree's depth now** (a stale low figure would make the top-up at the transaction, and a
    /// `NoSpace` after the store, reachable with little growth), so it only ever costs the read it was meant to save.
    pub fn reserve_pages_at(&mut self, pages: u64, depth: u64) -> R<Reservation> {
        let now = self.vol.tree.depth(&mut self.vol.pool)?;
        self.reserve_pages_priced(pages, depth.max(now))
    }

    /// `reserve_pages_at` with the depth taken as given, **for tests of the top-up** (a promise priced for a tree shallower than it is): a server never calls it.
    #[doc(hidden)]
    pub fn reserve_pages_priced(&mut self, pages: u64, depth: u64) -> R<Reservation> {
        if pages == 0 || pages > MAX_RUN_PAGES {
            return Err(Error::Invalid.into());
        }
        let blocks = run_cost(
            pages,
            depth,
            fsfmt::tree::TXN_GROWTH_LEVELS + fsfmt::tree::SIT_GROWTH_LEVELS,
        );
        self.vol.pool.reserve_blocks(blocks)?;
        Ok(Reservation { blocks, pages })
    }

    /// Give a promise back (its pages were cut, its file went, its grant was taken back, or what was left of it after a transaction).
    pub fn release_promise(&mut self, mut r: Reservation) -> R<()> {
        let blocks = core::mem::take(&mut r.blocks);
        let out = self.vol.pool.unreserve_blocks(blocks);
        if out.is_err() {
            // (a double release: nothing was held, and nothing is left to lose)
            r.blocks = 0;
        }
        Ok(out?)
    }

    /// A promise priced for a run of `r.pages` pages is needed for fewer (the rest of its grant was revoked and was never dirtied): price it for `pages` pages and give the difference back, so that
    /// a thousand files of one dirty byte each do not hold a thousand runs' worth. `pages` 0 is for [`Fs::release_promise`]. Never raises a promise.
    pub fn shrink_promise(&mut self, r: &mut Reservation, pages: u64) -> R<()> {
        if pages == 0 || pages >= r.pages {
            return Ok(());
        }
        let depth = self.vol.tree.depth(&mut self.vol.pool)?;
        let blocks = run_cost(
            pages,
            depth,
            fsfmt::tree::TXN_GROWTH_LEVELS + fsfmt::tree::SIT_GROWTH_LEVELS,
        );
        if blocks < r.blocks {
            self.vol.pool.unreserve_blocks(r.blocks - blocks)?;
            r.blocks = blocks;
        }
        r.pages = pages;
        Ok(())
    }

    /// Blocks promised and not yet spent (for the tests, and for the status the server keeps).
    pub fn reserved(&self) -> u64 {
        self.vol.pool.reserved()
    }

    /// Takes by write-back transactions that went beyond their promise (always 0 for a promise priced by `reserve_pages`).
    pub fn overruns(&self) -> u64 {
        self.vol.pool.overruns()
    }

    /// Write back the dirty pages of one grant: `runs` are `(offset, bytes)` of whole pages (the offset a multiple of the page size; the pages need not be adjacent), written in **one
    /// transaction** with the blocks of `promise`, which is spent by it. The promise is **priced again** at the tree's depth now (a tree that deepened while the grant sat): if it is short and the
    /// pool cannot promise the difference, the answer is `NoSpace` and nothing was written. The size and mtime change once, at the end. Returns the bytes written and what is left of the promise
    /// (the caller gives it back with `release_promise`); on an error nothing changed and the promise comes back whole (`Err((error, promise))`).
    pub fn write_runs(
        &mut self,
        id: NodeId,
        runs: &[(u64, &[u8])],
        mut promise: Reservation,
    ) -> Result<(usize, Reservation), (FsError, Reservation)> {
        let mut pages = 0u64;
        let mut end = 0u64;
        let mut bytes = 0usize;
        for (o, d) in runs {
            let e = o.checked_add(d.len() as u64);
            if o % BLOCK as u64 != 0 || e.is_none() {
                return Err((Error::BadRange.into(), promise));
            }
            pages += (d.len() as u64).div_ceil(BLOCK as u64);
            end = end.max(e.unwrap_or(0));
            bytes += d.len();
        }
        if pages > promise.pages {
            return Err((Error::Invalid.into(), promise));
        }
        let n = match self.file_for_write(id) {
            Ok(n) => n,
            Err(e) => return Err((e, promise)),
        };
        if bytes == 0 {
            return Ok((0, promise));
        }
        if end > self.limits.max_file as u64 {
            return Err((Error::TooBig.into(), promise));
        }
        let grow = end.saturating_sub(n.size);
        if self.counters.bytes + grow > self.limits.max_bytes as u64 {
            return Err((Error::Quota.into(), promise));
        }
        // (priced again, for the tree as it is now)
        let need = match self.vol.tree.depth(&mut self.vol.pool) {
            Ok(depth) => run_cost(pages, depth, fsfmt::tree::TXN_GROWTH_LEVELS),
            Err(e) => return Err((e.into(), promise)),
        };
        if need > promise.blocks {
            if let Err(e) = self.vol.pool.reserve_blocks(need - promise.blocks) {
                return Err((e.into(), promise));
            }
            promise.blocks = need;
        }
        if let Err(e) = self.vol.pool.begin_draw(promise.blocks) {
            return Err((e.into(), promise));
        }
        let r = self.txn(|fs| {
            for (o, d) in runs {
                let mut at = *o;
                let mut rest = *d;
                while !rest.is_empty() {
                    let (b, off) = (at / BLOCK as u64, (at % BLOCK as u64) as usize);
                    let take = (BLOCK - off).min(rest.len());
                    fs.write_block(id, b, off, &rest[..take])?;
                    at += take as u64;
                    rest = &rest[take..];
                }
            }
            let mut m = fs.inode(id)?;
            m.size = m.size.max(end);
            m.mtime = fs.now;
            fs.put_inode(id, &m)?;
            fs.counters.bytes += grow;
            Ok(())
        });
        let left = self.vol.pool.end_draw();
        promise.blocks = left;
        match r {
            // (spent: what is left is for giving back, and no other transaction may lean on it)
            Ok(()) => {
                promise.pages = 0;
                Ok((bytes, promise))
            }
            Err(e) => Err((e, promise)),
        }
    }

    /// Replace `data.len()` bytes at `o` of block `b` (read-modify-write into a fresh block).
    fn write_block(&mut self, id: NodeId, b: u64, o: usize, data: &[u8]) -> R<()> {
        let old = self.get(&k_extent(id, b))?.map(|v| Ptr::decode(&v));
        let mut blk = match &old {
            Some(p) if data.len() < BLOCK => self.vol.pool.read_data(p)?,
            _ => [0u8; BLOCK],
        };
        blk[o..o + data.len()].copy_from_slice(data);
        let p = self.vol.pool.write_data(&blk)?;
        let mut v = [0u8; 32];
        p.encode(&mut v);
        self.put(&k_extent(id, b), &v)?;
        if let Some(old) = old {
            self.vol.pool.retire(&old)?;
        }
        Ok(())
    }

    /// Drop every block of `id` from block number `from` on.
    fn truncate_blocks(&mut self, id: NodeId, from: u64) -> R<()> {
        let (lo, hi) = (k_extent(id, from), k_extent(id.saturating_add(1), 0));
        while let Some((k, v)) = self.first(&lo, &hi)? {
            if v.len() != 32 {
                return Err(FsError::Corrupt);
            }
            self.vol.pool.retire(&Ptr::decode(&v))?;
            self.del_found(&k)?;
        }
        Ok(())
    }

    /// Make the file `size` bytes long (zero-filled growth, truncating shrink).
    pub fn set_size(&mut self, id: NodeId, size: u64) -> R<()> {
        let n = self.file_for_write(id)?;
        if size > self.limits.max_file as u64 {
            return Err(Error::TooBig.into());
        }
        if size > n.size && self.counters.bytes + (size - n.size) > self.limits.max_bytes as u64 {
            return Err(Error::Quota.into());
        }
        let shrinking = size < n.size;
        self.txn_with(shrinking, |fs| {
            if size < n.size {
                // whole blocks past the new end go; the tail of the last block is zeroed so a later growth reads zeros
                fs.truncate_blocks(id, size.div_ceil(BLOCK as u64))?;
                let o = (size % BLOCK as u64) as usize;
                if o != 0 {
                    let b = size / BLOCK as u64;
                    if fs.get(&k_extent(id, b))?.is_some() {
                        let zeros = [0u8; BLOCK];
                        fs.write_block(id, b, o, &zeros[o..])?;
                    }
                }
                fs.counters.bytes = sub(fs.counters.bytes, n.size - size)?;
            } else {
                fs.counters.bytes += size - n.size;
            }
            let mut m = fs.inode(id)?;
            m.size = size;
            m.mtime = fs.now;
            fs.put_inode(id, &m)
        })
    }
}
