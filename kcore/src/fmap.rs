//! An ordered map with **fallible growth** (KT9, T177): the `PageMap` idea with keys. A `BTreeMap` allocates a node inside `insert` and cannot
//! say no; this map allocates only in `reserve`, which can, so the kernel decides whether it has the room *before* it commits to anything, and
//! the step that follows (`insert_reserved`) allocates nothing.
//!
//! Layout: an outer `Vec` of chunks, each a sorted `Vec<(K, V)>` made once with room for `CHUNK` entries and never grown. A lookup is two binary
//! searches. An insert into a full chunk splits it into a spare chunk; a removal that empties a chunk, or leaves two neighbours that fit in
//! one, gives a chunk back to the spare list (which keeps one: the rest are dropped), so **removal never allocates**. Chunks are never empty.
//! What removals leave in the vectors' capacity is given back by `trim` (and by the next `reserve`): the owner calls it where an allocation may
//! be made, so a map that shrank holds what `entry_bytes` charges its entries (T254). `forbid(unsafe_code)`.

#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unreachable
)] // INVARIANT: chunk and entry indices come from the map's own searches over non-empty chunks; counts are bounded by memory; a one-element vector is a one-element box

use crate::chunkvec::ChunkVec;
use crate::fbox::FBox;
use alloc::vec::Vec;
use core::ops::{Bound, RangeBounds};

/// Entries per chunk.
pub const CHUNK: usize = 16;
/// The most inserts one `reserve` can promise room for.
pub const MAX_RESERVE: usize = 4;

/// What one entry of an `FMap` whose entries (key and value together) are `entry` bytes holds of the kernel heap at most, as the allocator
/// charges it (T254, OD153 Q3): its share of the chunks. A map of `n` entries keeps at most `4n / CHUNK + 1` chunks (`remove` merges neighbours
/// that fit in half a chunk; a split leaves two halves), each a block of `CHUNK` entries (`charged_bytes` of it) and a slot of the outer vector,
/// which at most doubles (`reserve` and `trim` keep its room within twice the chunks and `MAX_RESERVE`). What every map with an entry holds
/// whatever its size (its first chunk, a spare chunk `reserve` keeps, the vectors' first blocks) is not an entry's: it is paid with the record that
/// owns the map (a VMO's index with the VMO's record, `job::VMO_RECORD_BYTES`). A map that shrank holds this once its owner has called `trim`.
pub const fn entry_bytes(entry: usize) -> u64 {
    let per_chunk = crate::job::charged_bytes((CHUNK * entry) as u64)
        .saturating_add(2 * core::mem::size_of::<Vec<()>>() as u64);
    per_chunk.div_ceil((CHUNK / 4) as u64)
}

/// The blocks (chunks in use plus spare ones) a map of up to `entries` entries needs at most so that no insert ever has to allocate a chunk: the
/// chunk count bound of [`entry_bytes`] (`4n / CHUNK + 1`) and one more for the split an insert makes before it counts.
pub const fn blocks_for(entries: usize) -> usize {
    entries.div_ceil(CHUNK / 4).saturating_add(2)
}

/// An allocation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoMem;

/// The entries every `FMap` iteration has stepped over since the process began (feature `count-visits`, host tests): a lookup (`get`, `range`'s start, `remove`) is a
/// binary search and steps over none, a walk steps over every entry it passes.
#[cfg(feature = "count-visits")]
static VISITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// See [`VISITS`].
#[cfg(feature = "count-visits")]
pub fn visits() -> u64 {
    VISITS.load(core::sync::atomic::Ordering::Relaxed)
}

#[inline(always)]
fn visit() {
    #[cfg(feature = "count-visits")]
    VISITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// An ordered map from `K` to `V` whose allocations are all in `reserve`.
#[derive(Debug)]
pub struct FMap<K, V> {
    /// The chunks in key order: the list itself in blocks of the stated order (OD227 point 7), so a map of a hundred thousand entries asks for
    /// no block above 64 KiB.
    chunks: ChunkVec<Vec<(K, V)>>,
    /// Empty chunks with room for `CHUNK` entries, for splits and the first insert.
    spare: Spares<K, V>,
    len: usize,
    /// Inserts that found no reserved room (a bug in the caller: the audits read it).
    short: u32,
    /// The blocks (chunks in use plus spares) the map keeps, whatever removals do ([`FMap::fit_for`]): `0` for a map whose owner promises nothing.
    floor: u32,
}

impl<K, V> Default for FMap<K, V> {
    fn default() -> Self {
        FMap::new()
    }
}

/// A position: chunk and index in it. `(chunks.len(), 0)` is the end.
type Pos = (usize, usize);

impl<K, V> FMap<K, V> {
    pub const fn new() -> FMap<K, V> {
        FMap {
            chunks: ChunkVec::new(),
            spare: Spares(None),
            len: 0,
            short: 0,
            floor: 0,
        }
    }
}

impl<K: Ord + Copy, V> FMap<K, V> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The blocks the map keeps ([`FMap::fit_for`]).
    fn floor(&self) -> usize {
        self.floor as usize
    }

    /// Inserts that went on without reserved room (zero in a correct kernel).
    pub fn short_inserts(&self) -> u32 {
        self.short
    }

    /// The largest block it holds, in bytes (the tests hold it to `chunkvec::BLOCK_BYTES`, OD227 point 7): the list of chunks, a chunk, the
    /// spare list.
    pub fn largest_block(&self) -> usize {
        let entry = core::mem::size_of::<(K, V)>();
        let mut most = self.chunks.largest_block().max(self.spare.largest_block());
        for c in self.chunks.iter().chain(self.spare.iter()) {
            most = most.max(c.capacity().saturating_mul(entry));
        }
        most
    }

    /// Chunks in use (a test reads it: the bound is `4 * len / CHUNK + 1`).
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Make sure the next `n` (at most `MAX_RESERVE`) inserts cannot fail and allocate nothing.
    pub fn reserve(&mut self, n: usize) -> Result<(), NoMem> {
        let n = n.min(MAX_RESERVE);
        // (room removals left beyond what the model charges goes first: this is a place that may allocate)
        self.trim();
        // (the outer vector and the spare list have room for a split of each of the `n` inserts)
        self.chunks.try_reserve(n).map_err(|_| NoMem)?;
        // (the spare list: room for the `n` chunks, and for the one `give_back` keeps)
        self.spare
            .try_reserve(n.max(1).saturating_sub(self.spare.len()))
            .map_err(|_| NoMem)?;
        while self.spare.len() < n {
            let mut c: Vec<(K, V)> = Vec::new();
            c.try_reserve_exact(CHUNK).map_err(|_| NoMem)?;
            self.spare.push(c); // (room was reserved above)
        }
        Ok(())
    }

    /// Is room made for the next `n` inserts (what `reserve(n)` makes), so that they allocate nothing? Allocates nothing itself (a caller under a lock
    /// asks it and leaves the reserve to a path that may allocate).
    pub fn has_room(&self, n: usize) -> bool {
        self.spare.len() >= n && self.chunks.capacity().saturating_sub(self.chunks.len()) >= n
    }

    /// Make the map able to take up to `entries` entries **with no allocation at all**, for as long as it is kept so: the blocks (chunks in use plus spares)
    /// are at least [`blocks_for`]`(entries)` and removals keep them (a removal that frees a chunk keeps it as a spare while the map is below the floor). So
    /// a caller that has promised `entries` and made room here may insert, remove and insert again (the moves between maps of an expiry, under a spin lock, in an
    /// interrupt) and never allocates, where `reserve` promises only the next few inserts. A smaller `entries` than before **lowers** the floor and gives the
    /// spares beyond it back (a free, no allocation). The call that grows it may allocate and can say no: nothing about the entries changes then.
    pub fn fit_for(&mut self, entries: usize) -> Result<(), NoMem> {
        let want = blocks_for(entries);
        if want <= self.floor() {
            self.lower_for(entries);
            return Ok(());
        }
        self.chunks
            .try_reserve(want.saturating_sub(self.chunks.len()))
            .map_err(|_| NoMem)?;
        self.spare
            .try_reserve(want.saturating_sub(self.spare.len()))
            .map_err(|_| NoMem)?;
        while self.chunks.len() + self.spare.len() < want {
            let mut c: Vec<(K, V)> = Vec::new();
            c.try_reserve_exact(CHUNK).map_err(|_| NoMem)?;
            self.spare.push(c); // (room was reserved above)
        }
        self.floor = u32::try_from(want).unwrap_or(u32::MAX);
        Ok(())
    }

    /// Is the map kept able to take `entries` entries with no allocation at all ([`FMap::fit_for`] of at least that many was made, and not lowered below it
    /// since)? Allocates nothing: a caller under a lock asks it, and leaves the `fit_for` to a path that may allocate.
    pub fn fits(&self, entries: usize) -> bool {
        self.floor() >= blocks_for(entries)
    }

    /// The lowering half of [`FMap::fit_for`]: the floor is the one `entries` needs if that is less than it was, and the spares beyond it are freed (one is
    /// kept). **Never allocates**, so a removal's caller (under a spin lock, in an interrupt) may make it.
    pub fn lower_for(&mut self, entries: usize) {
        let want = blocks_for(entries);
        if want < self.floor() {
            self.floor = u32::try_from(want).unwrap_or(u32::MAX);
        }
        while self.chunks.len() + self.spare.len() > self.floor() && self.spare.len() > 1 {
            self.spare.pop();
        }
    }

    /// `reserve(1)` and then the insert. Returns the value the key had.
    pub fn try_insert(&mut self, k: K, v: V) -> Result<Option<V>, NoMem> {
        self.reserve(1)?;
        Ok(self.insert_reserved(k, v))
    }

    /// Insert using room `reserve` promised. Without it the call still works when it can (`short_inserts` counts the miss) and otherwise the
    /// entry goes into a chunk grown past `CHUNK`, which allocates: only a caller that skipped `reserve` can see that, and the audits flag it.
    pub fn insert_reserved(&mut self, k: K, v: V) -> Option<V> {
        let Some(ci) = self.chunk_for(&k) else {
            // no chunks yet: the first one
            let mut c = self.take_spare();
            c.push((k, v));
            self.chunks.push(c);
            self.len += 1;
            return None;
        };
        let chunk = &mut self.chunks[ci];
        match chunk.binary_search_by(|e| e.0.cmp(&k)) {
            Ok(i) => Some(core::mem::replace(&mut chunk[i].1, v)),
            Err(i) => {
                self.len += 1;
                if chunk.len() < CHUNK {
                    chunk.insert(i, (k, v));
                    return None;
                }
                // split: the upper half goes to a spare chunk placed after this one
                let mut upper = self.take_spare();
                let chunk = &mut self.chunks[ci];
                let half = CHUNK / 2;
                upper.extend(chunk.drain(half..));
                if i <= half {
                    chunk.insert(i, (k, v));
                } else {
                    upper.insert(i - half, (k, v));
                }
                self.chunks.insert(ci + 1, upper);
                None
            }
        }
    }

    fn take_spare(&mut self) -> Vec<(K, V)> {
        self.spare.pop().unwrap_or_else(|| {
            self.short = self.short.saturating_add(1);
            Vec::with_capacity(CHUNK)
        })
    }

    /// The chunk whose range holds or should hold `k`: the first whose last key is at least `k`, else the last chunk.
    fn chunk_for(&self, k: &K) -> Option<usize> {
        if self.chunks.is_empty() {
            return None;
        }
        let ci = self
            .chunks
            .partition_point(|c| c.last().is_some_and(|e| e.0 < *k));
        Some(ci.min(self.chunks.len() - 1))
    }

    /// First position whose key is `>= k` (`strict`: `> k`).
    fn bound_pos(&self, k: &K, strict: bool) -> Pos {
        let ci = self.chunks.partition_point(|c| {
            c.last()
                .is_some_and(|e| if strict { e.0 <= *k } else { e.0 < *k })
        });
        // (past the last chunk said without a lookup: the table's out-of-line path costs a call, KT5)
        if ci >= self.chunks.len() {
            return (self.chunks.len(), 0);
        }
        match self.chunks.get(ci) {
            None => (self.chunks.len(), 0),
            Some(c) => (
                ci,
                c.partition_point(|e| if strict { e.0 <= *k } else { e.0 < *k }),
            ),
        }
    }

    fn find(&self, k: &K) -> Option<(usize, usize)> {
        let ci = self.chunk_for(k)?;
        let i = self.chunks.get(ci)?.binary_search_by(|e| e.0.cmp(k)).ok()?;
        Some((ci, i))
    }

    pub fn get(&self, k: &K) -> Option<&V> {
        let (c, i) = self.find(k)?;
        Some(&self.chunks[c][i].1)
    }

    pub fn get_mut(&mut self, k: &K) -> Option<&mut V> {
        let (c, i) = self.find(k)?;
        Some(&mut self.chunks[c][i].1)
    }

    pub fn contains_key(&self, k: &K) -> bool {
        self.find(k).is_some()
    }

    /// Remove `k`. Never allocates. Not O(log n) overall: the search is O(log n), the shift inside the chunk at most `CHUNK` entries, and a removal that
    /// frees or merges a chunk shifts the list of chunks too, O(n / CHUNK) (the commit message of 36212b4e said "O(log n) removal": this is the cost).
    pub fn remove(&mut self, k: &K) -> Option<V> {
        let (ci, i) = self.find(k)?;
        let (_, v) = self.chunks[ci].remove(i);
        self.len -= 1;
        if self.chunks[ci].is_empty() {
            if let Some(c) = self.chunks.remove(ci) {
                self.give_back(c);
            }
        } else {
            self.merge_at(ci);
        }
        Some(v)
    }

    /// `remove`, the value dropped in place (nothing is returned: a large value is not moved through the caller's frame, KT13).
    pub fn discard(&mut self, k: &K) {
        let _ = self.remove(k);
    }

    /// Merge chunk `ci` with a neighbour when both fit in half a chunk (keeps the chunk count within 4n / CHUNK + 1). A frame of its own (KT13).
    #[inline(never)]
    fn merge_at(&mut self, ci: usize) {
        let half = CHUNK / 2;
        if ci + 1 < self.chunks.len() && self.chunks[ci].len() + self.chunks[ci + 1].len() <= half {
            if let Some(mut next) = self.chunks.remove(ci + 1) {
                self.chunks[ci].append(&mut next);
                self.give_back(next);
            }
        } else if ci > 0 && self.chunks[ci - 1].len() + self.chunks[ci].len() <= half {
            if let Some(mut cur) = self.chunks.remove(ci) {
                self.chunks[ci - 1].append(&mut cur);
                self.give_back(cur);
            }
        }
    }

    fn give_back(&mut self, mut c: Vec<(K, V)>) {
        c.clear();
        // (one spare is kept, the rest dropped, so a map that shrank does not keep the chunks of its peak; a spare a `reserve` made is never
        // dropped here, so its promise holds; freeing allocates nothing)
        if (self.spare.is_empty() || self.chunks.len() + self.spare.len() < self.floor())
            && self.spare.len() < self.spare.capacity()
        {
            self.spare.push(c);
        }
    }

    /// Give back the room removals left in the outer vector and the spare list: each is cut to its length and `MAX_RESERVE` when it has more
    /// than that and more than twice its length (T254: so the map holds what `entry_bytes` charges its entries and its owner's record). A pending reservation of up to
    /// `MAX_RESERVE` inserts is kept. **It may allocate** (the smaller vector), so it is not part of a removal (KT9): the owner calls it after
    /// removals, where an allocation may be made. Best effort and never fails: if the smaller vector cannot be had, the room stays until the next
    /// `trim` or `reserve`.
    pub fn trim(&mut self) {
        let floor = self.floor();
        self.chunks
            .trim(MAX_RESERVE.max(floor.saturating_sub(self.chunks.len())));
        self.spare
            .trim(MAX_RESERVE.max(floor.saturating_sub(self.spare.len())));
    }

    /// Change the key of an entry in place (never allocates). `new` must keep the order: it lies between the keys on either side of `old`, as when
    /// a region's start moves up inside its own gap. Returns false (nothing changed) if `old` is absent or `new` would break the order.
    pub fn rekey(&mut self, old: &K, new: K) -> bool {
        let Some((ci, i)) = self.find(old) else {
            return false;
        };
        let prev = if i > 0 {
            self.chunks[ci].get(i - 1).map(|e| e.0)
        } else if ci > 0 {
            self.chunks[ci - 1].last().map(|e| e.0)
        } else {
            None
        };
        let next = self.chunks[ci]
            .get(i + 1)
            .map(|e| e.0)
            .or_else(|| self.chunks.get(ci + 1).and_then(|c| c.first()).map(|e| e.0));
        if prev.is_some_and(|p| p >= new) || next.is_some_and(|n| n <= new) {
            return false;
        }
        self.chunks[ci][i].0 = new;
        true
    }

    /// Every entry, mutably, in key order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.chunks.iter_mut().flat_map(|c| {
            c.iter_mut().map(|e| {
                visit();
                (&e.0, &mut e.1)
            })
        })
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.iter_mut().map(|(_, v)| v)
    }

    pub fn clear(&mut self) {
        while let Some(c) = self.chunks.pop() {
            self.give_back(c);
        }
        self.len = 0;
    }

    pub fn iter(&self) -> Range<'_, K, V> {
        self.range(..)
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    pub fn first_key_value(&self) -> Option<(&K, &V)> {
        self.chunks.first()?.first().map(|e| (&e.0, &e.1))
    }

    pub fn last_key_value(&self) -> Option<(&K, &V)> {
        self.chunks.last()?.last().map(|e| (&e.0, &e.1))
    }

    /// Entries whose keys lie in `r`, in key order (double-ended).
    pub fn range<R: RangeBounds<K>>(&self, r: R) -> Range<'_, K, V> {
        let front = match r.start_bound() {
            Bound::Unbounded => (0, 0),
            Bound::Included(k) => self.bound_pos(k, false),
            Bound::Excluded(k) => self.bound_pos(k, true),
        };
        let back = match r.end_bound() {
            Bound::Unbounded => (self.chunks.len(), 0),
            Bound::Included(k) => self.bound_pos(k, true),
            Bound::Excluded(k) => self.bound_pos(k, false),
        };
        // (an inverted range is empty)
        let back = if back < front { front } else { back };
        Range {
            map: self,
            front,
            back,
        }
    }
}

/// The iterator of `range` and `iter`.
pub struct Range<'a, K, V> {
    map: &'a FMap<K, V>,
    front: Pos,
    back: Pos,
}

impl<'a, K, V> Iterator for Range<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        visit();
        let (ci, i) = self.front;
        let e = &self.map.chunks[ci][i];
        self.front = if i + 1 < self.map.chunks[ci].len() {
            (ci, i + 1)
        } else {
            (ci + 1, 0)
        };
        Some((&e.0, &e.1))
    }
}

impl<K, V> DoubleEndedIterator for Range<'_, K, V> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        visit();
        let (ci, i) = self.back;
        self.back = if i > 0 {
            (ci, i - 1)
        } else {
            (ci - 1, self.map.chunks[ci - 1].len() - 1)
        };
        let e = &self.map.chunks[self.back.0][self.back.1];
        Some((&e.0, &e.1))
    }
}

/// An ordered set with fallible growth.
#[derive(Debug, Default)]
pub struct FSet<K>(FMap<K, ()>);

impl<K: Ord + Copy> FSet<K> {
    pub const fn new() -> FSet<K> {
        FSet(FMap::new())
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn contains(&self, k: &K) -> bool {
        self.0.contains_key(k)
    }
    pub fn reserve(&mut self, n: usize) -> Result<(), NoMem> {
        self.0.reserve(n)
    }
    pub fn try_insert(&mut self, k: K) -> Result<bool, NoMem> {
        Ok(self.0.try_insert(k, ())?.is_none())
    }
    pub fn insert_reserved(&mut self, k: K) -> bool {
        self.0.insert_reserved(k, ()).is_none()
    }
    pub fn remove(&mut self, k: &K) -> bool {
        self.0.remove(k).is_some()
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &K> {
        self.0.keys()
    }
    /// The keys in `r`, in order, from the first of them found by a search (not a walk from the start: a cursor over the set, KW1).
    pub fn range<R: RangeBounds<K>>(&self, r: R) -> impl Iterator<Item = &K> {
        self.0.range(r).map(|(k, _)| k)
    }
    pub fn clear(&mut self) {
        self.0.clear()
    }
}

impl<K: Ord + Copy, V> core::ops::Index<&K> for FMap<K, V> {
    type Output = V;
    /// The value for `k`; panics if there is none (as `BTreeMap`'s index does).
    #[allow(clippy::expect_used)] // INVARIANT: the documented contract of an index
    fn index(&self, k: &K) -> &V {
        self.get(k).expect("no entry for the key")
    }
}

/// The spare chunks, in blocks of their own (OD227 point 7: a list of a hundred thousand is no one block), and behind a box so the map itself stays small (KT13):
/// the list is made on the first `try_reserve`, which is where allocation is allowed.
#[derive(Debug)]
struct Spares<K, V>(Option<FBox<SpareList<K, V>>>);

type SpareList<K, V> = ChunkVec<Vec<(K, V)>>;

impl<K, V> Spares<K, V> {
    fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |l| l.len())
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn capacity(&self) -> usize {
        self.0.as_ref().map_or(0, |l| l.capacity())
    }
    fn largest_block(&self) -> usize {
        self.0.as_ref().map_or(0, |l| l.largest_block())
    }
    fn iter(&self) -> impl Iterator<Item = &Vec<(K, V)>> {
        self.0.iter().flat_map(|l| l.iter())
    }
    fn pop(&mut self) -> Option<Vec<(K, V)>> {
        self.0.as_mut().and_then(|l| l.pop())
    }
    /// (room was reserved: with none, the chunk is dropped, as a `ChunkVec::push` past its room would have allocated)
    fn push(&mut self, c: Vec<(K, V)>) {
        if let Some(l) = self.0.as_mut() {
            l.push(c);
        }
    }
    fn try_reserve(&mut self, n: usize) -> Result<(), NoMem> {
        if self.0.is_none() {
            self.0 = Some(FBox::try_new(ChunkVec::new()).map_err(|_| NoMem)?);
        }
        match self.0.as_mut() {
            Some(l) => l.try_reserve(n),
            None => Err(NoMem),
        }
    }
    fn trim(&mut self, keep: usize) {
        if let Some(l) = self.0.as_mut() {
            l.trim(keep);
        }
    }
}
