//! The copy-on-write B+tree (FS-SPEC section 3, F1): byte-string keys and values, every change writes new blocks along the
//! path from a leaf to the root and retires the old ones, and a **commit** closes a generation and yields a [`Snapshot`] that
//! stays readable (none of its blocks is overwritten or reused) until it is released. No block is ever modified in place.

use crate::device::Device;
use crate::node::{Kids, Leaf, Node, Ptr, CAP};
use crate::pool::{Pool, PoolError};
use crate::{MAX_KEY, MAX_VALUE};
use falloc::{FVec, NoMemory};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeError {
    Pool(PoolError),
    /// An empty key, or one over `MAX_KEY`.
    BadKey,
    /// A value over `MAX_VALUE`.
    BadValue,
    /// A structural rule broken (found by `verify`).
    Structure(&'static str),
}

impl From<PoolError> for TreeError {
    fn from(e: PoolError) -> TreeError {
        TreeError::Pool(e)
    }
}

impl From<NoMemory> for TreeError {
    fn from(_: NoMemory) -> TreeError {
        TreeError::Pool(PoolError::NoMemory)
    }
}

/// A committed root: the tree as it was when generation `gen` closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub root: Option<Ptr>,
    pub gen: u64,
}

/// What `verify` found.
#[derive(Debug, PartialEq, Eq)]
pub struct Verified {
    pub entries: usize,
    pub nodes: usize,
    /// Levels above the leaves (0: the root is a leaf).
    pub height: u8,
    /// Every block address the tree reaches, sorted.
    pub reachable: FVec<u64>,
}

/// A right sibling made by a split, with the bound that routes to it.
/// Key/value pairs in key order.
pub type Entries = Leaf;
/// One entry of a tree: its key and its value.
pub type Entry = (FVec<u8>, FVec<u8>);

type Split = Option<(FVec<u8>, Ptr)>;

pub struct Tree {
    root: Option<Ptr>,
}

/// Result of inserting below a node: its replacement, and a right sibling if it had to split.
struct Ins {
    left: Ptr,
    split: Split,
    old: Option<FVec<u8>>,
    level: u8,
}

enum Del {
    Unchanged,
    Empty,
    Replaced(Ptr),
}

/// The child of an internal node that covers `key`: the last bound at or below it among the second entry on, else the first.
fn route(kids: &[(FVec<u8>, Ptr)], key: &[u8]) -> usize {
    kids[1..].partition_point(|(b, _)| b.as_slice() <= key)
}

/// Where to cut the `n` entries of the given sizes so both halves are non-empty and the larger is as small as it can be (so that both fit a block).
fn cut(n: usize, size: impl Fn(usize) -> usize) -> usize {
    let total: usize = (0..n).map(&size).sum();
    let mut acc = 0;
    let (mut best, mut best_max) = (1, usize::MAX);
    for i in 0..n - 1 {
        acc += size(i);
        let m = acc.max(total - acc);
        if m < best_max {
            best_max = m;
            best = i + 1;
        }
    }
    best
}

/// The entries of `v` from `at` on, moved out into a vector of their own (a refusal leaves `v` as it was).
fn split_off<T>(v: &mut FVec<T>, at: usize) -> Result<FVec<T>, NoMemory> {
    let mut right = FVec::try_with_capacity(v.len() - at)?;
    while v.len() > at {
        if let Some(x) = v.pop() {
            right.try_push(x)?;
        }
    }
    right.reverse();
    Ok(right)
}

/// The most a node's block can hold of children (an internal node's entries are at least `2 + PTR_LEN` bytes: the first has no bound, the rest at least one byte). The tree's fan-out for [`meta_blocks`].
pub const FANOUT: u64 = (CAP / (2 + crate::node::PTR_LEN + 1)) as u64;

/// How many levels one transaction of at most 64 pages may add to the tree: what a transaction is priced for beyond the depth it runs at. **A stated shape, not a proof**: splits shrink roughly
/// geometrically from the leaves up (each level has about a fan-out's fewer of them), so a run's few dozen keys deepen the tree by one level; a root split leaves the new root with two children, and
/// it takes several more level-1 splits to split it again, so a second level needs a run far larger than 64 pages. A probe of 70 max-size entries in one transaction did take a tree from
/// depth 1 to 3, which the price tolerates through [`meta_blocks`]'s gross count (its `min(keys, FANOUT^r)` copy term is loose on the upper levels), and a transaction that finds the tree deeper than
/// it was priced for is topped up or refused whole.
pub const TXN_GROWTH_LEVELS: u64 = 1;

/// How many levels the tree may deepen **while a promise sits** (other writers' keys, a grant waiting for its pages to be dirtied), beyond the one the transaction itself may add: what a promise is
/// priced for beyond the depth it is made at. A tree that deepens by more than this while a promise sits is topped up when its transaction runs, and the transaction is refused whole (`NoSpace`,
/// nothing written) if the pool cannot promise the difference: the one place the rule is a stated shape and not a proof (2 levels at a fan-out of at least 6 is 36 times the nodes).
pub const SIT_GROWTH_LEVELS: u64 = 2;

/// The most blocks a transaction that changes `keys` keys (puts and deletes) of a tree `depth` levels deep (a lone leaf is 1) takes: **gross**, every node it writes counts, and the peak of the
/// nodes alive at once adds two (a node's new copy is written before its old one is retired, `Pool::retire`). It is the cost a writeback reserves for its metadata (STR10), so that it never meets
/// a full disk; the data blocks of a run are counted by the caller. Sound term by term, for any tree and any keys (no assumption about how full a node is):
///
/// * **Level `r` from the root** (`r` = 0 is the root, `depth - 1` the leaves) has at most `FANOUT^r` nodes, and each of the `keys` operations changes one node of it, so at most
///   `min(keys, FANOUT^r)` of its nodes are rewritten.
/// * **Each operation splits at most one node of each level** (an insert that overflows a leaf splits it, and the split overflows its parent only by the one child it adds; a delete's merge writes one
///   node more for each level it climbs), and a split or a merge writes one node more than a rewrite. So each level writes at most `keys` more.
/// * The root's own split is the level above it, counted when the caller prices `depth + TXN_GROWTH_LEVELS`.
///
/// So the total is `sum over r < depth of (min(keys, FANOUT^r) + keys)`, plus 2. The sum saturates. It is loose (ten blocks a page for a run of 64 pages at depth 5): the ticket's rule is that a
/// promise is never short, and the slack is the price. Tested on trees adversarial in shape (full leaves, 255-byte names) in `doofs/tests/space.rs`, and against a transaction of many entries whose splits
/// reach the root, `meta_blocks_covers_a_run_that_splits_every_level` in `fsfmt/tests` (the `+ keys` term is what covers it: without it the bound is below what the transaction takes).
pub fn meta_blocks(keys: u64, depth: u64) -> u64 {
    let mut total = 2u64;
    let mut nodes_at = 1u64;
    let mut left = depth.max(1);
    while left > 0 {
        if nodes_at >= keys {
            // (every level from here has room for all of the keys: the same term for each)
            return total.saturating_add(left.saturating_mul(keys.saturating_mul(2)));
        }
        total = total.saturating_add(nodes_at).saturating_add(keys);
        nodes_at = nodes_at.saturating_mul(FANOUT);
        left -= 1;
    }
    total
}

impl Default for Tree {
    fn default() -> Self {
        Self::new()
    }
}

impl Tree {
    pub fn new() -> Tree {
        Tree { root: None }
    }

    /// Continue from a committed root (new changes copy on write from it).
    pub fn from_snapshot(s: &Snapshot) -> Tree {
        Tree { root: s.root }
    }

    /// A tree rooted at `root` (a pointer remembered earlier, to put a tree back).
    pub fn from_root(root: Option<Ptr>) -> Tree {
        Tree { root }
    }

    pub fn root(&self) -> Option<Ptr> {
        self.root
    }

    /// How many levels the tree has (an empty tree and a lone leaf: 1). One read of the root, which the block cache holds: a server asks once for each promise it makes or checks.
    pub fn depth<D: Device>(&self, pool: &mut Pool<D>) -> Result<u64, TreeError> {
        match self.root {
            None => Ok(1),
            Some(r) => Ok(u64::from(pool.read_node(&r)?.level()) + 1),
        }
    }

    /// Close the open generation: the tree as it is now is the snapshot, retained until `release`.
    pub fn commit<D: Device>(&self, pool: &mut Pool<D>) -> Result<Snapshot, NoMemory> {
        let s = Snapshot {
            root: self.root,
            gen: pool.open_gen,
        };
        pool.pin(s.gen)?;
        pool.open_gen += 1;
        Ok(s)
    }

    /// Let go of a snapshot; its blocks may be reused by the next `reclaim`.
    pub fn release<D: Device>(pool: &mut Pool<D>, s: &Snapshot) {
        pool.unpin(s.gen);
    }

    fn check_kv(key: &[u8], value: Option<&[u8]>) -> Result<(), TreeError> {
        if key.is_empty() || key.len() > MAX_KEY {
            return Err(TreeError::BadKey);
        }
        if value.is_some_and(|v| v.len() > MAX_VALUE) {
            return Err(TreeError::BadValue);
        }
        Ok(())
    }

    // ------------------------------------------------------------------------------------------------------- reading

    /// The value of `key` in the tree rooted at `root`.
    pub fn get_at<D: Device>(
        pool: &mut Pool<D>,
        root: Option<Ptr>,
        key: &[u8],
    ) -> Result<Option<FVec<u8>>, TreeError> {
        let mut at = root;
        while let Some(p) = at {
            match pool.read_node(&p)? {
                Node::Leaf(mut e) => {
                    return Ok(e
                        .binary_search_by(|(k, _)| k.as_slice().cmp(key))
                        .ok()
                        .and_then(|i| e.swap_remove(i))
                        .map(|(_, v)| v))
                }
                Node::Internal { kids, .. } => at = Some(kids[route(&kids, key)].1),
            }
        }
        Ok(None)
    }

    pub fn get<D: Device>(
        &self,
        pool: &mut Pool<D>,
        key: &[u8],
    ) -> Result<Option<FVec<u8>>, TreeError> {
        Self::get_at(pool, self.root, key)
    }

    /// Visit the entries with `lo <= key < hi` (either bound optional) of the tree rooted at `root`, in key order, until `f` answers `Ok(false)` or an
    /// error. It allocates nothing beyond the nodes it reads, one per level (FA7). `f` is given the pool, to read with. **`f` may change the tree only if
    /// `root` is a root that no block of is freed meanwhile** (the root a transaction began at: what it retires from there goes to the retired list, and
    /// is reused only after a commit); otherwise take one entry at a time ([`Tree::first_in`]).
    pub fn for_each_in<D: Device, E: From<TreeError>>(
        pool: &mut Pool<D>,
        root: Option<Ptr>,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
        f: &mut impl FnMut(&mut Pool<D>, &[u8], &[u8]) -> Result<bool, E>,
    ) -> Result<(), E> {
        if let Some(p) = root {
            Self::visit_node(pool, &p, lo, hi, f)?;
        }
        Ok(())
    }

    fn visit_node<D: Device, E: From<TreeError>>(
        pool: &mut Pool<D>,
        p: &Ptr,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
        f: &mut impl FnMut(&mut Pool<D>, &[u8], &[u8]) -> Result<bool, E>,
    ) -> Result<bool, E> {
        match pool.read_node(p).map_err(TreeError::from)? {
            Node::Leaf(e) => {
                for (k, v) in &e {
                    if lo.is_none_or(|l| k.as_slice() >= l)
                        && hi.is_none_or(|h| k.as_slice() < h)
                        && !f(pool, k, v)?
                    {
                        return Ok(false);
                    }
                }
            }
            Node::Internal { kids, .. } => {
                for i in 0..kids.len() {
                    // keys of child i are below the next bound: skip it when they all fall below `lo`
                    if let (Some(l), Some((nb, _))) = (lo, kids.get(i + 1)) {
                        if nb.as_slice() <= l {
                            continue;
                        }
                    }
                    // and when its own bound is already at or past `hi`
                    if i > 0 && hi.is_some_and(|h| kids[i].0.as_slice() >= h) {
                        break;
                    }
                    if !Self::visit_node(pool, &kids[i].1, lo, hi, f)? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    /// The first entry with `lo <= key < hi`, copied out: a step of a walk that changes the tree under it.
    pub fn first_in<D: Device>(
        pool: &mut Pool<D>,
        root: Option<Ptr>,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
    ) -> Result<Option<Entry>, TreeError> {
        Ok(Self::range_limited(pool, root, lo, hi, 1)?.pop())
    }

    /// The entries with `lo <= key < hi`, collected. For a range the caller knows is short (and for tests and tools).
    pub fn range_at<D: Device>(
        pool: &mut Pool<D>,
        root: Option<Ptr>,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
    ) -> Result<Entries, TreeError> {
        Self::range_limited(pool, root, lo, hi, usize::MAX)
    }

    /// As `range_at`, stopping after `limit` entries.
    pub fn range_limited<D: Device>(
        pool: &mut Pool<D>,
        root: Option<Ptr>,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
        limit: usize,
    ) -> Result<Entries, TreeError> {
        let mut out = Entries::new();
        if limit > 0 {
            Self::for_each_in::<D, TreeError>(pool, root, lo, hi, &mut |_, k, v| {
                out.try_push((FVec::try_from_slice(k)?, FVec::try_from_slice(v)?))?;
                Ok(out.len() < limit)
            })?;
        }
        Ok(out)
    }

    pub fn range<D: Device>(
        &self,
        pool: &mut Pool<D>,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
    ) -> Result<Entries, TreeError> {
        Self::range_at(pool, self.root, lo, hi)
    }

    // ------------------------------------------------------------------------------------------------------ inserting

    /// Set `key` to `value`; returns the value it replaced.
    pub fn insert<D: Device>(
        &mut self,
        pool: &mut Pool<D>,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<FVec<u8>>, TreeError> {
        Self::check_kv(key, Some(value))?;
        let r = Self::ins(pool, self.root, key, value)?;
        self.root = Some(match r.split {
            None => r.left,
            Some((bound, right)) => {
                let mut kids = Kids::try_with_capacity(2)?;
                kids.try_push((FVec::new(), r.left))?;
                kids.try_push((bound, right))?;
                pool.write_node(&Node::Internal {
                    level: r.level + 1,
                    kids,
                })?
            }
        });
        Ok(r.old)
    }

    fn ins<D: Device>(
        pool: &mut Pool<D>,
        at: Option<Ptr>,
        key: &[u8],
        value: &[u8],
    ) -> Result<Ins, TreeError> {
        let Some(p) = at else {
            let mut e = Leaf::try_with_capacity(1)?;
            e.try_push((FVec::try_from_slice(key)?, FVec::try_from_slice(value)?))?;
            let left = pool.write_node(&Node::Leaf(e))?;
            return Ok(Ins {
                left,
                split: None,
                old: None,
                level: 0,
            });
        };
        match pool.read_node(&p)? {
            Node::Leaf(mut e) => {
                let old = match e.binary_search_by(|(k, _)| k.as_slice().cmp(key)) {
                    Ok(i) => Some(core::mem::replace(
                        &mut e[i].1,
                        FVec::try_from_slice(value)?,
                    )),
                    Err(i) => {
                        e.try_insert(
                            i,
                            (FVec::try_from_slice(key)?, FVec::try_from_slice(value)?),
                        )?;
                        None
                    }
                };
                let (left, split) = Self::write_leaf(pool, e)?;
                pool.retire(&p)?;
                Ok(Ins {
                    left,
                    split,
                    old,
                    level: 0,
                })
            }
            Node::Internal { level, mut kids } => {
                let i = route(&kids, key);
                let child = Self::ins(pool, Some(kids[i].1), key, value)?;
                kids[i].1 = child.left;
                if let Some((bound, right)) = child.split {
                    kids.try_insert(i + 1, (bound, right))?;
                }
                let (left, split) = Self::write_internal(pool, level, kids)?;
                pool.retire(&p)?;
                Ok(Ins {
                    left,
                    split,
                    old: child.old,
                    level,
                })
            }
        }
    }

    /// Write a leaf, or two if its entries do not fit one block; returns the left pointer and the right with its bound.
    fn write_leaf<D: Device>(pool: &mut Pool<D>, e: Leaf) -> Result<(Ptr, Split), TreeError> {
        let node = Node::Leaf(e);
        if node.size() <= CAP {
            return Ok((pool.write_node(&node)?, None));
        }
        let Node::Leaf(mut e) = node else {
            unreachable!()
        };
        let at = cut(e.len(), |i| 4 + e[i].0.len() + e[i].1.len());
        let right = split_off(&mut e, at)?;
        let bound = right[0].0.try_clone()?;
        let l = pool.write_node(&Node::Leaf(e))?;
        let r = pool.write_node(&Node::Leaf(right))?;
        Ok((l, Some((bound, r))))
    }

    fn write_internal<D: Device>(
        pool: &mut Pool<D>,
        level: u8,
        kids: Kids,
    ) -> Result<(Ptr, Split), TreeError> {
        let node = Node::Internal { level, kids };
        if node.size() <= CAP {
            return Ok((pool.write_node(&node)?, None));
        }
        let Node::Internal { mut kids, .. } = node else {
            unreachable!()
        };
        let at = cut(kids.len(), |i| 34 + kids[i].0.len());
        let right = split_off(&mut kids, at)?;
        let bound = right[0].0.try_clone()?;
        let l = pool.write_node(&Node::Internal { level, kids })?;
        let r = pool.write_node(&Node::Internal { level, kids: right })?;
        Ok((l, Some((bound, r))))
    }

    // ------------------------------------------------------------------------------------------------------ deleting

    /// Remove `key`; returns the value it had.
    pub fn delete<D: Device>(
        &mut self,
        pool: &mut Pool<D>,
        key: &[u8],
    ) -> Result<Option<FVec<u8>>, TreeError> {
        Self::check_kv(key, None)?;
        let Some(root) = self.root else {
            return Ok(None);
        };
        let (d, old) = Self::del(pool, &root, key)?;
        match d {
            Del::Unchanged => {}
            Del::Empty => self.root = None,
            Del::Replaced(p) => self.root = Some(p),
        }
        // an internal root with one child is that child
        while let Some(r) = self.root {
            match pool.read_node(&r)? {
                Node::Internal { kids, .. } if kids.len() == 1 => {
                    pool.retire(&r)?;
                    self.root = Some(kids[0].1);
                }
                _ => break,
            }
        }
        Ok(old)
    }

    fn del<D: Device>(
        pool: &mut Pool<D>,
        p: &Ptr,
        key: &[u8],
    ) -> Result<(Del, Option<FVec<u8>>), TreeError> {
        match pool.read_node(p)? {
            Node::Leaf(mut e) => {
                let Ok(i) = e.binary_search_by(|(k, _)| k.as_slice().cmp(key)) else {
                    return Ok((Del::Unchanged, None));
                };
                let old = e.remove(i).map(|(_, v)| v);
                pool.retire(p)?;
                if e.is_empty() {
                    return Ok((Del::Empty, old));
                }
                Ok((Del::Replaced(pool.write_node(&Node::Leaf(e))?), old))
            }
            Node::Internal { level, mut kids } => {
                let i = route(&kids, key);
                let (d, old) = Self::del(pool, &kids[i].1, key)?;
                match d {
                    Del::Unchanged => return Ok((Del::Unchanged, old)),
                    Del::Empty => {
                        kids.remove(i);
                    }
                    Del::Replaced(np) => {
                        kids[i].1 = np;
                        Self::merge_small(pool, &mut kids, i)?;
                    }
                }
                pool.retire(p)?;
                if kids.is_empty() {
                    return Ok((Del::Empty, old));
                }
                Ok((
                    Del::Replaced(pool.write_node(&Node::Internal { level, kids })?),
                    old,
                ))
            }
        }
    }

    /// If child `i` is small and fits together with a neighbour in one block, merge them (two blocks retired, one written).
    fn merge_small<D: Device>(
        pool: &mut Pool<D>,
        kids: &mut Kids,
        i: usize,
    ) -> Result<(), TreeError> {
        if kids.len() < 2 {
            return Ok(());
        }
        let node = pool.read_node(&kids[i].1)?;
        if node.size() >= CAP / 4 {
            return Ok(());
        }
        // merge with the right neighbour if there is one, else the left
        let (a, b) = if i + 1 < kids.len() {
            (i, i + 1)
        } else {
            (i - 1, i)
        };
        let (na, nb) = (pool.read_node(&kids[a].1)?, pool.read_node(&kids[b].1)?);
        if na.size() + nb.size() > CAP {
            return Ok(());
        }
        let merged = match (na, nb) {
            (Node::Leaf(mut x), Node::Leaf(y)) => {
                x.try_extend(y)?;
                Node::Leaf(x)
            }
            (Node::Internal { level, kids: mut x }, Node::Internal { kids: mut y, .. }) => {
                // the right half's first bound becomes the parent's separator for it
                y[0].0 = kids[b].0.try_clone()?;
                x.try_extend(y)?;
                Node::Internal { level, kids: x }
            }
            _ => return Err(TreeError::Structure("siblings of different kinds")),
        };
        // (an internal merge can grow by the parent's separator replacing a shorter first bound: check what is built)
        if merged.size() > CAP {
            return Ok(());
        }
        let p = pool.write_node(&merged)?;
        let (ra, rb) = (kids[a].1, kids[b].1);
        pool.retire(&ra)?;
        pool.retire(&rb)?;
        kids[a].1 = p;
        kids.remove(b);
        Ok(())
    }

    // ------------------------------------------------------------------------------------------------------ checking

    /// Walk the tree at `root` (committed at `gen`) and check every rule: every pointer's check field and header, node
    /// layout, keys in order and inside the bounds the parents give, all leaves at one depth, no empty node, no block born
    /// after `gen`.
    pub fn verify_at<D: Device>(
        pool: &mut Pool<D>,
        root: Option<Ptr>,
        gen: u64,
    ) -> Result<Verified, TreeError> {
        let mut v = Verified {
            entries: 0,
            nodes: 0,
            height: 0,
            reachable: FVec::new(),
        };
        if let Some(p) = root {
            let top = pool.read_node(&p)?;
            v.height = top.level();
            Self::verify_node(pool, &p, v.height, None, None, gen, &mut v)?;
        }
        v.reachable.sort_unstable();
        if v.reachable.windows(2).any(|w| w[0] == w[1]) {
            return Err(TreeError::Structure("a block is reached twice"));
        }
        Ok(v)
    }

    pub fn verify<D: Device>(&self, pool: &mut Pool<D>) -> Result<Verified, TreeError> {
        let gen = pool.open_gen;
        Self::verify_at(pool, self.root, gen)
    }

    fn verify_node<D: Device>(
        pool: &mut Pool<D>,
        p: &Ptr,
        level: u8,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
        gen: u64,
        v: &mut Verified,
    ) -> Result<(), TreeError> {
        if p.gen > gen {
            return Err(TreeError::Structure("a block born after the snapshot"));
        }
        let node = pool.read_node(p)?;
        if node.level() != level {
            return Err(TreeError::Structure("a node at the wrong level"));
        }
        if node.is_empty() {
            return Err(TreeError::Structure("an empty node"));
        }
        v.nodes += 1;
        v.reachable.try_push(p.addr)?;
        match node {
            Node::Leaf(e) => {
                for (k, _) in &e {
                    if lo.is_some_and(|l| k.as_slice() < l) || hi.is_some_and(|h| k.as_slice() >= h)
                    {
                        return Err(TreeError::Structure("a key outside its parent's bounds"));
                    }
                }
                v.entries += e.len();
            }
            Node::Internal { kids, .. } => {
                for i in 0..kids.len() {
                    if i > 0 {
                        let b = kids[i].0.as_slice();
                        if lo.is_some_and(|l| b < l) || hi.is_some_and(|h| b >= h) {
                            return Err(TreeError::Structure(
                                "a bound outside its parent's bounds",
                            ));
                        }
                    }
                    let clo = if i == 0 {
                        lo
                    } else {
                        Some(kids[i].0.as_slice())
                    };
                    let chi = kids.get(i + 1).map(|(b, _)| b.as_slice()).or(hi);
                    Self::verify_node(pool, &kids[i].1, level - 1, clo, chi, gen, v)?;
                }
            }
        }
        Ok(())
    }
}
