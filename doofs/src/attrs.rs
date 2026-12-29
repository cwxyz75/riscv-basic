//! Attributes, indexes and queries (FS-SPEC 9.1) on the disk: the same operations, errors and results as `memfs`.
//!
//! * An attribute is the record `08 id name -> type, first part of the value` (at most `PART` bytes of it), and a value longer than
//!   that has the rest in the records `0c id name 00 part` (parts 1, 2, 3). A user index is the definition `09 name -> type,
//!   number:u32` and one entry `0a number:u32 key id` per node that has an attribute of that name and type; the number comes from
//!   the counter record `0d` (never reused); the built-in indexes (number 0 name, 1 size, 2 mtime) have entries for every linked
//!   node but the root, kept up to date by `put_inode` and `set_name`.
//! * The index key in an entry is the **escaped** key (a zero byte becomes `00 ff`, the end is `00 01`), so that the entries
//!   sort by `(key, id)` whatever the keys' lengths.
//! * A query is a range scan over one index, filtered to the nodes strictly below the directory.

use crate::{
    inode_at, k_id, prefix_end, u64_of, Fs, FsError, Inode, K_ATTR, K_ATTRMORE, K_IDXDEF,
    K_IDXNEXT, K_INDEX, K_NAMEOF, MAX_KEY, PART, R, ROOT,
};
use falloc::{FVec, NoMemory};
use fsfmt::node::Ptr;
use fsfmt::pool::Pool;
use fsfmt::{Device, Tree};
pub use memfs::{AttrType, Term};
use memfs::{
    Error, Kind, BUILTIN_MTIME, BUILTIN_NAME, BUILTIN_SIZE, MAX_ATTR_NAME, MAX_ATTR_VALUE,
    MAX_INDEX_VALUE, MAX_QUERY,
};

/// The longest path the collecting `query` can build (the tests'; a server hands `query_visit` a buffer of its reply's size).
const QUERY_PATH: usize = 64 * 1024;

/// The most work one `query` call does: index entries examined plus parent-walk steps (16 pages' worth of `MAX_QUERY`), and, so
/// that a call always makes progress, the rest of its first entry's walk (at most the depth of the tree). A call that
/// spends it answers the hits so far with a resume cursor. A bound on one call's work, not a count of anything on the volume.
pub const QUERY_BUDGET: usize = 16 * MAX_QUERY;

/// One query result: the node, its key, and its path relative to the directory queried.
#[derive(Debug, PartialEq, Eq)]
pub struct Hit {
    pub id: u64,
    pub key: FVec<u8>,
    pub path: FVec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct QueryResult {
    pub hits: FVec<Hit>,
    /// There were more matches than `max`, or the call's work budget ran out.
    pub more: bool,
    /// Set only when the budget stopped the call: the `(key, id)` of the last index entry examined, to ask again `after`. (When `max`
    /// stopped it, the last hit is the cursor.)
    pub resume: Option<(FVec<u8>, u64)>,
}

/// Where [`Fs::query_visit`] puts its hits: the bytes are lent for the call.
pub trait HitSink {
    /// Take one hit, or answer `false` if there is no room for it: the walk stops, as at `max`, and the hit is not counted.
    fn hit(&mut self, id: u64, key: &[u8], path: &[u8]) -> bool;
}

/// How a query ended: what [`QueryResult`] says beyond its hits.
#[derive(Debug, Clone, Copy)]
pub struct QueryEnd {
    pub more: bool,
    resume: Option<Cursor>,
}

impl QueryEnd {
    /// The cursor to ask again `after`, if the work budget stopped the call.
    pub fn resume(&self) -> Option<(&[u8], u64)> {
        self.resume.as_ref().map(|c| (&c.key[..c.len], c.id))
    }
}

/// An index entry's key and node, held by value (a key fits a tree key).
#[derive(Debug, Clone, Copy)]
struct Cursor {
    key: [u8; MAX_KEY],
    len: usize,
    id: u64,
}

pub const IDX_NAME: u32 = 0;
pub const IDX_SIZE: u32 = 1;
pub const IDX_MTIME: u32 = 2;
/// The first number a user index gets (the counter record starts here).
pub(crate) const FIRST_USER: u32 = 3;
/// The bytes before an entry's escaped key: `0a` and the 4-byte index number.
pub(crate) const ENTRY_HEAD: usize = 5;
/// What an attribute costs against the metadata quota beyond its name and value, and an index beyond its name.
pub(crate) const ATTR_OVERHEAD: usize = 32;
pub(crate) const INDEX_OVERHEAD: usize = 64;

/// A key with every zero byte doubled to `00 ff` and a `00 01` at the end: prefix-free, and bytewise order is preserved.
pub fn esc(key: &[u8]) -> Result<FVec<u8>, NoMemory> {
    let mut out = FVec::try_with_capacity(key.len() + 2)?;
    esc_into(&mut out, key)?;
    Ok(out)
}

fn esc_into(out: &mut FVec<u8>, key: &[u8]) -> Result<(), NoMemory> {
    for &b in key {
        out.try_push(b)?;
        if b == 0 {
            out.try_push(0xff)?;
        }
    }
    out.try_extend_from_slice(&[0, 1])?;
    Ok(())
}

/// `parts` one after another.
fn cat(parts: &[&[u8]]) -> Result<FVec<u8>, NoMemory> {
    let mut out = FVec::try_with_capacity(parts.iter().map(|p| p.len()).sum())?;
    for p in parts {
        out.try_extend_from_slice(p)?;
    }
    Ok(out)
}

/// The key (unescaped, into `key`: its length is answered) and id of an index entry's tree key `0a idx:u32 escaped id`.
pub(crate) fn parse_entry(k: &[u8], key: &mut [u8; MAX_KEY]) -> Option<(usize, u64)> {
    if k.len() < ENTRY_HEAD + 2 + 8 {
        return None;
    }
    let id = u64::from_be_bytes(k[k.len() - 8..].try_into().ok()?);
    let body = &k[ENTRY_HEAD..k.len() - 8];
    let (mut i, mut n) = (0, 0);
    while i < body.len() {
        let b = body[i];
        if b == 0 {
            match body.get(i + 1) {
                Some(0xff) => i += 2,
                Some(1) if i + 2 == body.len() => return Some((n, id)),
                _ => return None,
            }
        } else {
            i += 1;
        }
        *key.get_mut(n)? = b;
        n += 1;
    }
    None
}

pub fn k_index(idx: u32, key: &[u8], id: u64) -> Result<FVec<u8>, NoMemory> {
    let mut k = FVec::try_with_capacity(ENTRY_HEAD + key.len() + 2 + 8)?;
    k.try_push(K_INDEX)?;
    k.try_extend_from_slice(&idx.to_be_bytes())?;
    esc_into(&mut k, key)?;
    k.try_extend_from_slice(&id.to_be_bytes())?;
    Ok(k)
}

pub(crate) fn k_attr(id: u64, name: &[u8]) -> Result<FVec<u8>, NoMemory> {
    cat(&[&[K_ATTR], &id.to_be_bytes(), name])
}

/// The prefix of the parts after the first of attribute `name` of `id`: `0c id name 00` (a name has no NUL, so it is prefix-free).
fn k_attrmore(id: u64, name: &[u8]) -> Result<FVec<u8>, NoMemory> {
    cat(&[&[K_ATTRMORE], &id.to_be_bytes(), name, &[0]])
}

fn k_idxdef(name: &[u8]) -> Result<FVec<u8>, NoMemory> {
    cat(&[&[K_IDXDEF], name])
}

/// The built-in index entries a node has (size and mtime; the name has its own record): none unless it is linked.
pub(crate) fn builtin_keys(n: &Inode) -> Option<[(u32, [u8; 8]); 2]> {
    (n.links == 1).then(|| {
        [
            (IDX_SIZE, n.size.to_be_bytes()),
            (IDX_MTIME, n.mtime.to_be_bytes()),
        ]
    })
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
    proto::file::valid_text(name).map_err(memfs::name_error)
}

fn ty_of(code: u8) -> R<AttrType> {
    AttrType::from_code(code).ok_or(FsError::Corrupt)
}

impl<D: Device> Fs<D> {
    /// The user indexes (name, type) in bytewise order. The built-in ones are not listed.
    pub fn indexes(&mut self) -> R<FVec<(FVec<u8>, AttrType)>> {
        let root = self.vol.tree.root();
        let mut out = FVec::new();
        Tree::for_each_in::<D, FsError>(
            &mut self.vol.pool,
            root,
            Some(&[K_IDXDEF]),
            Some(&[K_IDXDEF + 1]),
            &mut |_, k, v| {
                if v.len() != 5 {
                    return Err(FsError::Corrupt);
                }
                out.try_push((FVec::try_from_slice(&k[1..])?, ty_of(v[0])?))
                    .map_err(|_| NoMemory)?;
                Ok(true)
            },
        )?;
        Ok(out)
    }

    fn index_def(&mut self, name: &[u8]) -> R<Option<(AttrType, u32)>> {
        match self.get(&k_idxdef(name)?)? {
            Some(v) if v.len() == 5 => Ok(Some((
                ty_of(v[0])?,
                u32::from_be_bytes(v[1..5].try_into().map_err(|_| FsError::Corrupt)?),
            ))),
            Some(_) => Err(FsError::Corrupt),
            None => Ok(None),
        }
    }

    /// The record `08 id name`: the type and the first part of the value.
    fn attr_first(&mut self, id: u64, name: &[u8]) -> R<Option<(AttrType, FVec<u8>)>> {
        match self.get(&k_attr(id, name)?)? {
            Some(mut v) if !v.is_empty() && v.len() <= 1 + PART => {
                let ty = ty_of(v[0])?;
                v.remove(0);
                Ok(Some((ty, v)))
            }
            Some(_) => Err(FsError::Corrupt),
            None => Ok(None),
        }
    }

    /// The whole attribute: the first record and the parts after it.
    fn attr_record(&mut self, id: u64, name: &[u8]) -> R<Option<(AttrType, FVec<u8>)>> {
        let Some((ty, mut value)) = self.attr_first(id, name)? else {
            return Ok(None);
        };
        // (only a value that filled its first record has more)
        if value.len() == PART {
            if let Some(rest) = self.get_parts(&k_attrmore(id, name)?, 1)? {
                value.try_extend_from_slice(&rest)?;
            }
        } else if self.get_parts(&k_attrmore(id, name)?, 1)?.is_some() {
            return Err(FsError::Corrupt);
        }
        if value.len() > MAX_ATTR_VALUE {
            return Err(FsError::Corrupt);
        }
        Ok(Some((ty, value)))
    }

    /// Set (replace) attribute `name` of `id`.
    pub fn attr_set(&mut self, id: u64, name: &[u8], ty: AttrType, value: &[u8]) -> R<()> {
        check_attr_name(name)?;
        if value.len() > MAX_ATTR_VALUE {
            return Err(Error::TooBig.into());
        }
        let key = ty.key(value)?; // type and length
        let n = self.inode(id)?;
        if n.readonly {
            return Err(Error::ReadOnly.into());
        }
        let def = self.index_def(name)?;
        if let Some((it, _)) = def {
            if it == ty && value.len() > MAX_INDEX_VALUE {
                return Err(Error::TooBig.into());
            }
        }
        let old = self.attr_record(id, name)?;
        let new_cost = name.len() + value.len() + ATTR_OVERHEAD;
        let old_cost = old
            .as_ref()
            .map_or(0, |(_, v)| name.len() + v.len() + ATTR_OVERHEAD);
        if new_cost > old_cost
            && self.counters.meta + (new_cost - old_cost) as u64 > self.limits.max_meta as u64
        {
            return Err(Error::Quota.into());
        }
        self.txn(|fs| {
            // the old value's parts first, then the new value: the first part with the type, the rest in `0c` records
            let more = k_attrmore(id, name)?;
            fs.del_parts(&more)?;
            let (head, rest) = value.split_at(value.len().min(PART));
            fs.put(&k_attr(id, name)?, &cat(&[&[ty as u8], head])?)?;
            fs.put_parts(&more, 1, rest)?;
            if let Some((it, idx)) = def {
                if let Some((ot, ov)) = &old {
                    if *ot == it {
                        fs.del(&k_index(
                            idx,
                            &it.key(ov).map_err(|_| FsError::Corrupt)?,
                            id,
                        )?)?;
                    }
                }
                if ty == it {
                    fs.put(&k_index(idx, &key, id)?, b"")?;
                }
            }
            let mut n = fs.inode(id)?;
            n.attr_cost = n.attr_cost - old_cost as u32 + new_cost as u32;
            fs.put_inode(id, &n)?;
            fs.counters.meta = fs.counters.meta - old_cost as u64 + new_cost as u64;
            Ok(())
        })
    }

    pub fn attr_get(&mut self, id: u64, name: &[u8]) -> R<(AttrType, FVec<u8>)> {
        check_attr_name(name)?;
        self.inode(id)?;
        self.attr_record(id, name)?.ok_or(Error::NoAttr.into())
    }

    pub fn attr_remove(&mut self, id: u64, name: &[u8]) -> R<()> {
        check_attr_name(name)?;
        let n = self.inode(id)?;
        if n.readonly {
            return Err(Error::ReadOnly.into());
        }
        let (ty, v) = self.attr_record(id, name)?.ok_or(Error::NoAttr)?;
        let def = self.index_def(name)?;
        let cost = name.len() + v.len() + ATTR_OVERHEAD;
        self.txn_reserve(|fs| {
            fs.del(&k_attr(id, name)?)?;
            fs.del_parts(&k_attrmore(id, name)?)?;
            if let Some((it, idx)) = def {
                if it == ty {
                    fs.del(&k_index(
                        idx,
                        &it.key(&v).map_err(|_| FsError::Corrupt)?,
                        id,
                    )?)?;
                }
            }
            let mut n = fs.inode(id)?;
            n.attr_cost = n
                .attr_cost
                .checked_sub(cost as u32)
                .ok_or(FsError::Corrupt)?;
            fs.put_inode(id, &n)?;
            fs.counters.meta = crate::sub(fs.counters.meta, cost as u64)?;
            Ok(())
        })
    }

    /// Visit the attribute names of `id` in bytewise order, strictly after `after`, until `f` says no more. Each name is lent from the node it
    /// is in: nothing is collected (FA7).
    pub fn attr_visit(
        &mut self,
        id: u64,
        after: Option<&[u8]>,
        f: &mut dyn FnMut(&[u8]) -> bool,
    ) -> R<()> {
        self.inode(id)?;
        let mut lo = k_attr(id, after.unwrap_or(b""))?;
        if after.is_some() {
            lo.try_push(0).map_err(|_| NoMemory)?;
        }
        let hi = k_attr(id.saturating_add(1), b"")?;
        let root = self.vol.tree.root();
        Tree::for_each_in::<D, FsError>(
            &mut self.vol.pool,
            root,
            Some(&lo),
            Some(&hi),
            &mut |_, k, _| Ok(f(&k[9..])),
        )
    }

    /// The attribute names of `id` in bytewise order.
    pub fn attr_list(&mut self, id: u64) -> R<FVec<FVec<u8>>> {
        let mut out = FVec::new();
        let mut short = Ok(());
        self.attr_visit(id, None, &mut |name| {
            short = FVec::try_from_slice(name).and_then(|n| out.try_push(n).map_err(|_| NoMemory));
            short.is_ok()
        })?;
        short?;
        Ok(out)
    }

    /// Remove every attribute of a node that is going away, and its entries.
    pub(crate) fn drop_attrs(&mut self, id: u64) -> R<()> {
        let (lo, hi) = (k_attr(id, b"")?, k_attr(id.saturating_add(1), b"")?);
        while let Some((k, v)) = self.first(&lo, &hi)? {
            let name = &k[9..];
            if let Some((it, idx)) = self.index_def(name)? {
                // (an indexed value is at most `MAX_INDEX_VALUE`: it is all in the first record)
                if v.first().copied() == Some(it as u8) {
                    let key = it.key(&v[1..]).map_err(|_| FsError::Corrupt)?;
                    self.del(&k_index(idx, &key, id)?)?;
                }
            }
            self.del_parts(&k_attrmore(id, name)?)?;
            self.del_found(&k)?;
        }
        Ok(())
    }

    /// Create an index on attribute `name` of type `ty` and back-fill it. Nothing changes on error.
    ///
    /// The number is the counter record's (`0d`), read and advanced in the transaction, so nothing counts the definitions; indexes have
    /// no count of their own (the metadata quota bounds them). The back-fill walks the attributes of the volume and puts each entry as it
    /// goes: its memory is one path of nodes, whatever the volume's size.
    pub fn make_index(&mut self, name: &[u8], ty: AttrType) -> R<()> {
        check_attr_name(name)?;
        if self.index_def(name)?.is_some() {
            return Err(Error::Exists.into());
        }
        let cost = name.len() + INDEX_OVERHEAD;
        self.txn(|fs| {
            // the back-fill walks the tree as it was when the transaction began: the entries it puts change the live tree, but no block of
            // this root is given out again before a commit
            let was = fs.vol.tree.root();
            let number = u32::from_be_bytes(
                fs.get(&[K_IDXNEXT])?
                    .ok_or(FsError::Corrupt)?
                    .as_slice()
                    .try_into()
                    .map_err(|_| FsError::Corrupt)?,
            );
            // (a number is never reused: the counter has no way back)
            let next = number.checked_add(1).ok_or(Error::Quota)?;
            fs.put(&[K_IDXNEXT], &next.to_be_bytes())?;
            // the back-fill: every value of that type, on any node, must be indexable
            let tree = &mut fs.vol.tree;
            Tree::for_each_in::<D, FsError>(
                &mut fs.vol.pool,
                was,
                Some(&[K_ATTR]),
                Some(&[K_ATTR + 1]),
                &mut |pool, k, v| {
                    if k.len() > 9 && &k[9..] == name && v.first().copied() == Some(ty as u8) {
                        if v.len() - 1 > MAX_INDEX_VALUE {
                            return Err(Error::TooBig.into());
                        }
                        let key = ty.key(&v[1..]).map_err(|_| FsError::Corrupt)?;
                        tree.insert(pool, &k_index(number, &key, u64_of(&k[1..9])?)?, b"")?;
                    }
                    Ok(true)
                },
            )?;
            if fs.counters.meta + cost as u64 > fs.limits.max_meta as u64 {
                return Err(Error::Quota.into());
            }
            fs.put(&k_idxdef(name)?, &index_def_value(ty, number))?;
            fs.counters.meta += cost as u64;
            Ok(())
        })
    }

    /// The live, linked nodes strictly below `dir` whose key in `index` matches `term`, ordered by `(key, id)`, strictly after
    /// `after` when given, at most `min(max, MAX_QUERY)` of them (FS-SPEC 9.1). One call does at most [`QUERY_BUDGET`] steps (entries
    /// examined and parent-walk steps; the first entry's walk is always finished): spent, it answers the hits so far with `more` and
    /// `resume`, the cursor to ask again `after`.
    pub fn query(
        &mut self,
        dir: u64,
        index: &[u8],
        term: &Term,
        after: Option<(&[u8], u64)>,
        max: usize,
    ) -> R<QueryResult> {
        struct Collect {
            hits: FVec<Hit>,
            short: bool,
        }
        impl HitSink for Collect {
            fn hit(&mut self, id: u64, key: &[u8], path: &[u8]) -> bool {
                let (Ok(key), Ok(path)) = (FVec::try_from_slice(key), FVec::try_from_slice(path))
                else {
                    self.short = true;
                    return false;
                };
                self.short = self.hits.try_push(Hit { id, key, path }).is_err();
                !self.short
            }
        }
        let mut path = FVec::new();
        path.try_resize(QUERY_PATH, 0).map_err(|_| NoMemory)?;
        let mut out = Collect {
            hits: FVec::new(),
            short: false,
        };
        let end = self.query_visit(dir, index, term, after, max, &mut path, &mut out)?;
        if out.short {
            return Err(Error::NoMemory.into());
        }
        let resume = match end.resume() {
            Some((k, id)) => Some((FVec::try_from_slice(k)?, id)),
            None => None,
        };
        Ok(QueryResult {
            hits: out.hits,
            more: end.more,
            resume,
        })
    }

    /// [`Fs::query`], each hit handed to `sink` as it is found, its path built in `path` (a path longer than that is `TooBig`). It holds one
    /// path of index nodes and one of the walk's, whatever the number of hits (FA7).
    #[allow(clippy::too_many_arguments)]
    pub fn query_visit(
        &mut self,
        dir: u64,
        index: &[u8],
        term: &Term,
        after: Option<(&[u8], u64)>,
        max: usize,
        path: &mut [u8],
        sink: &mut dyn HitSink,
    ) -> R<QueryEnd> {
        if self.inode(dir)?.kind != Kind::Dir {
            return Err(Error::NotDirectory.into());
        }
        let (ty, idx) = if index == BUILTIN_NAME {
            (AttrType::Bytes, IDX_NAME)
        } else if index == BUILTIN_SIZE {
            (AttrType::U64, IDX_SIZE)
        } else if index == BUILTIN_MTIME {
            (AttrType::U64, IDX_MTIME)
        } else {
            self.index_def(index)?.ok_or(Error::NoIndex)?
        };
        let (lo, hi, eq) = match term {
            Term::Eq(v) => (None, None, Some(ty.key(v)?)),
            Term::Range { lo, hi } => (
                lo.as_deref().map(|v| ty.key(v)).transpose()?,
                hi.as_deref().map(|v| ty.key(v)).transpose()?,
                None,
            ),
        };
        // the scan bounds in tree keys
        let number = idx.to_be_bytes();
        let prefix: &[u8] = &[K_INDEX, number[0], number[1], number[2], number[3]];
        let mut start = match (&eq, &lo) {
            (Some(e), _) => cat(&[prefix, &esc(e)?])?,
            (None, Some(l)) => cat(&[prefix, &esc(l)?])?,
            (None, None) => cat(&[prefix])?,
        };
        let end = match (&eq, &hi) {
            (Some(e), _) => cat(&[prefix, &esc(e)?, &[0xff; 9]])?,
            (None, Some(h)) => cat(&[prefix, &esc(h)?])?,
            (None, None) => prefix_end(prefix)?,
        };
        if let Some((ak, aid)) = after {
            // the first key after the pair (ak, aid): the entry's own bytes with a zero appended
            let mut k = k_index(idx, ak, aid)?;
            k.try_push(0).map_err(|_| NoMemory)?;
            if *k > *start {
                start = k;
            }
        }
        let walk = Walker {
            root: self.vol.tree.root(),
            below: dir,
            bound: self.walk_bound(),
        };
        let max = max.min(MAX_QUERY);
        let mut hits = 0usize;
        let mut more = false;
        let mut spent = false;
        let mut last = Cursor {
            key: [0; MAX_KEY],
            len: 0,
            id: 0,
        };
        let mut left = QUERY_BUDGET;
        let mut examined = false;
        let mut steps = 0u64;
        let mut cur = [0u8; MAX_KEY];
        Tree::for_each_in::<D, FsError>(
            &mut self.vol.pool,
            walk.root,
            Some(&start),
            Some(&end),
            &mut |pool, k, _| {
                let (len, id) = parse_entry(k, &mut cur).ok_or(FsError::Corrupt)?;
                if left == 0 {
                    // the budget is spent: stop where the last examined entry was (it is in `last`)
                    more = true;
                    spent = true;
                    return Ok(false);
                }
                left -= 1;
                steps += 1;
                if id != ROOT && id != dir {
                    match walk.path_below(pool, id, path, &mut left, !examined, &mut steps)? {
                        Walk::OutOfBudget => {
                            // not examined: the cursor stays at the entry before it
                            more = true;
                            spent = true;
                            return Ok(false);
                        }
                        Walk::Outside => {}
                        // a hit whose path is longer than a reply ends the page before it, and is an error at the head of one
                        Walk::TooLong => {
                            if hits == 0 {
                                return Err(FsError::Fs(Error::TooBig));
                            }
                            more = true;
                            return Ok(false);
                        }
                        Walk::Below(at) => {
                            if hits == max || !sink.hit(id, &cur[..len], &path[at..]) {
                                more = true;
                                return Ok(false);
                            }
                            hits += 1;
                        }
                    }
                }
                last = Cursor { key: cur, len, id };
                examined = true;
                Ok(true)
            },
        )?;
        #[cfg(any(test, feature = "model"))]
        {
            self.steps += steps;
        }
        // (`resume` is for the budget only: when `max` stopped the call, the last hit is the cursor)
        Ok(QueryEnd {
            more,
            resume: (spent && examined).then_some(last),
        })
    }
}

/// What a query's parent walks share.
struct Walker {
    root: Option<Ptr>,
    below: u64,
    /// More steps than live nodes is a parent cycle on a damaged volume.
    bound: u64,
}

impl Walker {
    /// The path of `id` relative to `below`, if `id` is strictly below it and linked all the way, written at the end of `path`. `left` is the
    /// call's remaining budget of steps: a walk that would spend more than it gives up, except when `first` (a call always finishes its first
    /// walk, so that it makes progress). Steps taken are subtracted.
    fn path_below<D: Device>(
        &self,
        pool: &mut Pool<D>,
        id: u64,
        path: &mut [u8],
        left: &mut usize,
        first: bool,
        counted: &mut u64,
    ) -> R<Walk> {
        let mut start = path.len();
        let mut at = id;
        let mut steps = 0u64;
        let mut over = false;
        while at != self.below {
            steps += 1;
            if steps > self.bound.saturating_add(1) {
                return Err(FsError::Corrupt);
            }
            if !first && *left == 0 {
                return Ok(Walk::OutOfBudget);
            }
            *left = left.saturating_sub(1);
            *counted += 1;
            let n = inode_at(pool, self.root, at)?;
            if n.links == 0 || at == ROOT {
                return Ok(Walk::Outside);
            }
            let Some(name) = Tree::get_at(pool, self.root, &k_id(K_NAMEOF, at))? else {
                return Ok(Walk::Outside);
            };
            // (a name that does not fit: the climb goes on, since only a node below the directory has a path to be too long)
            let slash = usize::from(start != path.len());
            match start.checked_sub(name.len() + slash) {
                Some(from) if !over => {
                    path[from..from + name.len()].copy_from_slice(&name);
                    if slash != 0 {
                        path[from + name.len()] = b'/';
                    }
                    start = from;
                }
                _ => over = true,
            }
            at = n.parent;
        }
        if over {
            return Ok(Walk::TooLong);
        }
        if start == path.len() {
            return Ok(Walk::Outside);
        }
        Ok(Walk::Below(start))
    }
}

/// The number of user index `name` (test hook: the tests read the number a definition holds).
#[cfg(any(test, feature = "model"))]
pub fn index_def_number_for_tests<D: Device>(fs: &mut Fs<D>, name: &[u8]) -> u32 {
    fs.index_def(name).unwrap().unwrap().1
}

/// The first number a user index gets (test hook for the counter record's start).
#[cfg(any(test, feature = "model"))]
pub const FIRST_USER_NUMBER: u32 = FIRST_USER;

/// How a parent walk ended.
enum Walk {
    /// The node is strictly below; its path starts here in the caller's buffer.
    Below(usize),
    /// It is not (or is not linked all the way).
    Outside,
    /// The call's budget ran out before the walk did.
    OutOfBudget,
    /// It is below, and its path does not fit the buffer.
    TooLong,
}

/// The value of an index definition: the type and the 32-bit number.
pub(crate) fn index_def_value(ty: AttrType, number: u32) -> [u8; 5] {
    let mut v = [0u8; 5];
    v[0] = ty as u8;
    v[1..].copy_from_slice(&number.to_be_bytes());
    v
}
